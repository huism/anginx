//! HTTP connection handling and server (Linux only, io_uring).
//!
//! Mirrors nginx:
//! - Request-processing driver: the process_request_line →
//!   process_request_headers → handler flow of `ngx_http_request.c`
//!   (mirrors ngx_http_request_handler)
//! - Semantic validation (Host/TE/CL/Connection): the branches of
//!   `ngx_http_process_request_headers` (see the error-code table in
//!   section 3 of docs/research/nginx-http-parsing.md)
//! - Keepalive decisions: `ngx_http_keepalive_handler` + the
//!   force-close status-code set
//! - Worker event-loop skeleton: the echo-server framework
//!   extended into an HTTP pipeline
//!
//! # Simplification decisions (deviations recorded in
//! # docs/user-guide.md §8)
//!
//! - Pipelining: batched requests within one read segment are served,
//!   but a request only after a completed response is fully parsed
//!   (trailing bytes of the same segment are kept and re-fed)
//! - Error pages are single-level (mirroring the
//!   recursive_error_pages off default)
//! - h2 multiplexed requests are serialized through a single active
//!   stream (nginx runs concurrent upstreams per stream)
//! - Signals: signalfd (SIGINT/SIGTERM/SIGQUIT → graceful stop,
//!   mirroring ngx_signal_process semantics); the master/worker
//!   process model lives in ngx-main

use std::borrow::Cow;
use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::mem;
use std::net::{SocketAddr, ToSocketAddrs};
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use io_uring::opcode;
use io_uring::types::{Fd, Timespec};
use libc::{signalfd_siginfo, sockaddr, sockaddr_storage, socklen_t};

#[cfg(target_os = "linux")]
use rustls::ServerConnection;

use ngx_core::slab::{Cookie, Slab};
use ngx_event::listener::{from_sockaddr, to_sockaddr, to_sockaddr_unix, Listener};
use ngx_event::ring::EventLoop;
use ngx_event::signal::SignalWatcher;

use crate::chunked::{decode_chunked, decoded_upto, ChunkDecoder, ChunkedError};
use crate::config;
use crate::config::{
    ErrorPageConfig, FastcgiTarget, HttpConfig, LocationConfig, LocationKind, ProxyPassConfig,
    ProxyTimeouts, ServerConfig, UpstreamServer,
};
use crate::fastcgi::{
    assemble_response, build_request, BuildError, HeadOutcome, HeadParser, RecordScanner,
};
use crate::h2::{H2Conn, H2Event, StreamPriority, PREFACE};
use crate::modules::{
    default_registry, FastcgiPlan, FilterCtx, LogCtx, ModuleRegistry, Phase, PhaseCtx,
    PhaseOutcome, ProxyPlan,
};
use crate::parse::status_line::{
    parse_status_line, ParsedStatusLine, StatusLineFeed, StatusLineParser,
};
use crate::parse::{
    HeaderError, HeadersFeed, HeadersParser, HttpVersion, Method, ParseError, ParsedHeader,
    ParsedRequest, RequestError, RequestFeed, RequestLine, RequestParser, UriFlags,
};
use crate::proxy::{self, BodyFraming};
use crate::response::{error_page, HttpResponse};
use crate::static_mod;
use crate::uri::normalize;

/// Read buffer capacity (single-buffer simplification of nginx's
/// `client_header_buffer_size` / large-buffer upgrade mechanism: 8192
/// matches the large_client_header_buffers default).
const READ_BUF_CAP: usize = 8192;

/// Synchronous file fast-path bound: a streamed body at or below this
/// size is read inline during the request cycle instead of going
/// through the chunked io_uring read/write waves (cf. the nginx
/// sendfile-off static handler, which performs its file IO in the
/// handler context — one write wave per request). Larger bodies keep
/// the async streaming path so the event loop never blocks on them.
const SYNC_FILE_MAX: u64 = 64 * 1024;

/// Synchronous write fast-path bound: responses at or below this size
/// are attempted as a direct non-blocking socket write during the
/// commit (cf. the nginx sendfile-off handler-context writev) — a
/// fully accepted response skips its write wave entirely. Larger
/// writes and all TLS ciphertext go through the async Write SQE path.
const SYNC_WRITE_MAX: usize = 64 * 1024;

/// FastCGI connection-pool capacity per target (idle connections kept
/// for reuse under `fastcgi_keep_conn`; a single-target `fastcgi_pass`
/// has no `keepalive` directive to size it, so a fixed modest bound —
/// cf. the upstream keepalive queue's per-group capacity).
const FASTCGI_POOL_CAP: usize = 8;

/// Synchronous write fast-path nesting bound: pipelined requests
/// re-feed synchronously through finish_response (feed → dispatch →
/// finalize → commit_write → sync write → finish → re-feed), so an
/// unbounded pipeline would grow the stack proportionally; beyond the
/// bound the write falls back to the async Write SQE path (flat — each
/// completion arrives as a fresh CQE).
const SYNC_WRITE_DEPTH_MAX: u32 = 16;

/// Streaming file chunk capacity: the dedicated read-buffer size of a
/// file session (bodies above the sync fast-path bound). Larger than
/// READ_BUF_CAP so big files cost fewer io_uring waves per request —
/// each wave is one submit_and_wait cycle; the buffer lives in
/// [`FileSess`] (heap allocation, address stable until the session
/// ends — the Read SQE target discipline).
const FILE_READ_CAP: usize = 256 * 1024;

/// Heartbeat period (stop check + ring liveness probe).
const HEARTBEAT_MS: u64 = 100;

/// Base count of persistent tasks (heartbeat/signal — baseline for
/// connection counting; accept tasks are counted dynamically per
/// listener, see active_connections)
const PERSISTENT_TASKS_BASE: usize = 2;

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
enum DeadlineKind {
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
struct DeadlineEntry {
    deadline: Instant,
    kind: DeadlineKind,
}

/// Heartbeat-driven deadline table (see [`DeadlineKind`]). At most one
/// entry per cookie: every arm point re-arms right after a fresh slab
/// insert (the cookie changes on each phase transition), so a re-arm
/// simply replaces the entry. Expiry is scanned once per heartbeat —
/// dispatch latency ≤ the heartbeat period (a documented deviation in
/// the same class as the DNS-polling and stop-signal paths).
#[derive(Default)]
struct DeadlineTable {
    entries: std::collections::HashMap<Cookie, DeadlineEntry>,
}

impl DeadlineTable {
    fn new() -> Self {
        Self::default()
    }

    /// Arm (or re-arm) the deadline for `cookie` — cf. ngx_add_timer:
    /// called at every operation registration; a previous entry for
    /// the same cookie is replaced.
    fn arm(&mut self, cookie: Cookie, d: Duration, kind: DeadlineKind) {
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
    fn purge(&mut self, cookie: Cookie) {
        self.entries.remove(&cookie);
    }

    /// Remove and return all entries expired at `now`.
    fn take_expired(&mut self, now: Instant) -> Vec<(Cookie, DeadlineKind)> {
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
    fn sweep_dead(&mut self, live: impl Fn(Cookie) -> bool) {
        self.entries.retain(|&c, _| live(c));
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The worker stop-signal set (mirrors ngx_signal.c). The worker
/// signal set (mirrors ngx_worker_process_init: QUIT graceful stop,
/// TERM/INT immediate termination, USR1 log reopen, WINCH noaccept —
/// ngx_noaccept). master.rs resets the inherited mask to this set
/// before forking children (ngx-event mask_only).
pub const WORKER_SIGNAL_SET: [libc::c_int; 5] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGQUIT,
    libc::SIGUSR1,
    libc::SIGWINCH,
];

// ---- slab tasks ----

// Conn variant ~384B (RequestParser contains Vec groups): the slab stores Arc heap objects,
// the Task body is not on the stack hot path; the difference is acceptable, no more boxing the parser.
#[allow(clippy::large_enum_variant)]
enum Task {
    /// accept task (carries the listener index — basis for chained
    /// registration across multiple listeners and TLS grouping)
    Accept(usize),
    Heartbeat,
    Signal(SignalTask),
    Conn(HttpConn),
    /// h2 upstream stream task (mirrors ngx_http_v2's stream →
    /// upstream binding — an independent slab task carrying a
    /// per-connection upstream state machine (proxy or fastcgi
    /// backend), borrowing the client fd for writes)
    H2Stream(Box<H2UpstreamStream>),
}

/// h2 connection-level upstream shared state (coordination between the
/// conn task and stream tasks: single active stream + queue + deferred
/// frame buffer under the single-writer discipline — the proxy and
/// fastcgi backends share it).
struct H2Shared {
    /// Active-stream occupancy (true = the stream task holds the
    /// client fd write right)
    busy: bool,
    /// Active stream id (criterion for RST_STREAM aborts)
    active: u32,
    /// client fd (reused by stream tasks queued later; valid while the
    /// conn is alive)
    client_fd: RawFd,
    /// Client address (remote_addr for the LOG phase — stream tasks
    /// have no access to the conn)
    remote_addr: String,
    /// Default-server fallback index for the synthesized-error
    /// error_page lookup (the stream tasks resolve the virtual server
    /// from the request's :authority; carried here the same way as
    /// remote_addr — the listener/SNI preference lives on the conn)
    server_idx: usize,
    /// Accepting listener index (the stream tasks scope the :authority
    /// matching to this listener's server group — cf. the nginx
    /// per-addr_conf virtual_names trees; set alongside server_idx at
    /// dispatch)
    listener_idx: usize,
    /// Idle stamp of the connection (cf. the ngx_http_v2_handle_connection
    /// keepalive arm): set when the last stream completes with an empty
    /// queue, cleared on every stream spawn. The heartbeat sweep reaps the
    /// conn after `keepalive_timeout` of idleness — or immediately while
    /// draining (cf. ngx_exiting finalizing).
    idle_since: Option<Instant>,
    /// Abort signal (RST_STREAM / connection close — checked at every
    /// operation entry point of stream tasks)
    abort: Arc<AtomicBool>,
    /// Queued upstream requests (fully resolved elements — proxy or
    /// fastcgi backend; the next stream task continues directly from
    /// them)
    queue: VecDeque<H2Queued>,
    /// Output frames deferred by the conn task during the busy period
    /// (stream tasks flush them on its behalf — single writer)
    pending_frames: Vec<u8>,
    /// Lead frame (SETTINGS — RFC 7540 §6.5 requires it on the wire
    /// before stream frames; flushed on the stream task's behalf
    /// before its first write — mirrors ngx_http_v2's init order)
    lead_frames: Vec<u8>,
    /// Shared rustls connection for TLS (TLS-h2 proxy: stream tasks
    /// encrypt while writing response frames on its behalf — cf.
    /// ngx_ssl_write; the conn read path accesses the same
    /// ServerConnection concurrently, mutex contention is minimal
    /// under the busy single-writer discipline)
    tls: Option<Arc<Mutex<rustls::ServerConnection>>>,
    /// Send-window mirror for the relay gating (bytes of credit —
    /// cf. the ngx_http_v2_filter_module limit =
    /// min(h2c->send_window, stream->send_window)): the conn task
    /// overwrites both from the H2Conn truth at every feed (after
    /// absorbing the relay's consumption); the stream task decrements
    /// them as it emits DATA. 0 credit → the stream task parks
    /// (win_blocked) and the conn task wakes it on the next
    /// increase (a NOP SQE on wake_cookie)
    win_conn: i32,
    win_stream: i32,
    /// Relay consumption since the last conn-task absorption (the
    /// truth accounting — the H2Conn lives in the conn task): the
    /// spent connection-window bytes, the spent stream-window bytes
    /// and the stream they belong to
    relay_spent_conn: i32,
    relay_spent_stream: i32,
    relay_spent_sid: u32,
    /// The stream task is parked on an exhausted window
    win_blocked: bool,
    wake_cookie: Option<Cookie>,
}

impl H2Shared {
    fn new() -> Self {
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
    fn take_next_queued(&mut self) -> Option<H2Queued> {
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
enum H2ReqOutcome {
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
enum H2Backend {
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
struct H2Queued {
    stream_id: u32,
    req: ParsedRequest,
    body: Vec<u8>,
    backend: H2Backend,
    /// Stream priority (mirrors ngx_http_v2_node_t weight/dependency —
    /// queue scheduling input; default = root / weight 1)
    priority: StreamPriority,
}

/// Upstream operation phase of an h2 stream task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum H2Op {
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
enum H2Up {
    /// proxy_pass upstream session
    Proxy(Box<ProxySession>),
    /// fastcgi_pass responder session
    Fastcgi(Box<FastcgiSession>),
}

impl H2Up {
    /// The responder fd (both sessions carry it; -1 = closed/pooled).
    fn fd(&self) -> RawFd {
        match self {
            H2Up::Proxy(s) => s.fd,
            H2Up::Fastcgi(s) => s.fd,
        }
    }

    /// Shutdown-first close (the armed read may still complete late
    /// into the session-owned buffer — cf. both sessions' `close_fd`).
    fn close_fd(&mut self) {
        match self {
            H2Up::Proxy(s) => s.close_fd(),
            H2Up::Fastcgi(s) => s.close_fd(),
        }
    }

    /// Phase timeouts (the merged `*_timeout` triple).
    fn timeouts(&self) -> &ProxyTimeouts {
        match self {
            H2Up::Proxy(s) => &s.timeouts,
            H2Up::Fastcgi(s) => &s.timeouts,
        }
    }

    /// Connect-SQE parts: the fd + the stable sockaddr address/length
    /// (the sockaddr lives inside the task Box heap — stable until the
    /// task teardown; cf. the register-site SAFETY notes).
    fn connect_parts(&self) -> (RawFd, *const sockaddr, socklen_t) {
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
    fn write_parts(&self) -> (RawFd, *const u8, usize) {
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
    fn bump_req(&mut self, n: usize) -> bool {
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
    fn set_sending(&mut self) {
        match self {
            H2Up::Proxy(s) => s.phase = ProxyPhase::Sending,
            H2Up::Fastcgi(s) => s.phase = FastcgiPhase::Sending,
        }
    }

    /// Re-target the socket after a connect failure (the failover
    /// path — proxy only in practice: the fastcgi targets are
    /// config-validated literals/unix sockets without a candidate
    /// list).
    fn set_connecting(&mut self, sa: sockaddr_storage, sa_len: socklen_t, fd: RawFd) {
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
struct H2UpstreamStream {
    shared: Arc<Mutex<H2Shared>>,
    stream_id: u32,
    req: ParsedRequest,
    /// Upstream state machine (**Box**: heap-stable addresses for the
    /// in-flight SQE references — sockaddr / req_buf / read_buf)
    backend: H2Up,
    /// Remaining resolved addresses for connect-level failover (cf.
    /// round_robin's naddrs peer budget — multi-address = multi-peer;
    /// a connect failure retries the next address before 502; empty
    /// for the fastcgi backend — no DNS path)
    dns_candidates: Vec<SocketAddr>,
    /// Retry policy (cf. ngx_http_upstream_next — the `error` class
    /// gate for connect-level address failover; `off` disables it;
    /// unused for the fastcgi backend — v1 has no retry)
    retry: config::NextUpstreamPolicy,
    op: H2Op,
    /// HEADERS frame already sent (error-path criterion: not sent →
    /// 502 frame; sent → RST)
    hdr_sent: bool,
    /// Pre-failure (resolve/socket failure → write the error frame
    /// directly, then finalize)
    dead: bool,
    /// Finalized state (set on the error path)
    dead_status: u16,
    /// Finalized response elements (used in the LOG phase)
    final_status: u16,
    final_headers: Vec<(String, String)>,
    /// END_STREAM already sent along with DATA (trailing-chunk
    /// criterion)
    end_stream_sent: bool,
    /// Frame bytes pending write to the client fd (HEADERS/DATA/RST)
    out_pending: Vec<u8>,
    write_off: usize,
    /// Decoded body bytes held over from a window-exhausted park
    /// (re-emitted on the wake — cf. h2_append_data_frames)
    relay_hold: Vec<u8>,
    /// Upstream read buffer — task-owned Arc: the armed_reads registry
    /// holds it while the Read SQE is in flight, so a late completion
    /// after task teardown never writes into freed memory (cf.
    /// ProxySession::read_buf)
    read_buf: Arc<[u8]>,
    /// LOG phase dependencies (registry clone + config)
    registry: ModuleRegistry,
    config: Arc<HttpConfig>,
}

impl H2UpstreamStream {
    /// Relay progress (backend-agnostic view of the streaming state):
    /// `(finishing, framing total, sent)` — `None` when no streaming
    /// state exists (the no-body / not-yet-started responses).
    fn relay_view(&self) -> Option<(bool, Option<usize>, usize)> {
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

/// Address buffer referenced by the accept SQE (stable heap address of
/// the Box, alive until the server is dropped).
struct AcceptCtx {
    addr: sockaddr_storage,
    len: socklen_t,
}

/// signalfd read task (mirrors ngx_signal_process's read loop).
struct SignalTask {
    watcher: SignalWatcher,
    /// signalfd read buffer. No-alias discipline: not accessed while
    /// the Read SQE is in flight (read only after on_signal receives
    /// the CQE; re-registration happens afterwards).
    info: UnsafeCell<signalfd_siginfo>,
}

// SAFETY (thread confinement): same as the echo server — the object is moved into the event
// loop thread by spawn and never shared across threads; UnsafeCell fields are accessed only on the event-loop thread.
unsafe impl Send for HttpConn {}
unsafe impl Sync for HttpConn {}
// h2 stream task: single-threaded event-loop model (UnsafeCell constrained by slab cookie generation
// discipline — cf. the HttpConn same-shape declaration)
unsafe impl Send for H2UpstreamStream {}
unsafe impl Sync for H2UpstreamStream {}
unsafe impl Send for SignalTask {}
unsafe impl Sync for SignalTask {}

#[derive(PartialEq, Eq, Clone, Copy)]
enum ConnState {
    Reading,
    Writing,
    /// TLS handshake phase (mirrors ngx_http_ssl_module's handshake
    /// state machine; encrypted reads/writes go through dedicated
    /// handlers, and on completion the connection moves to the
    /// Reading/Writing plaintext pipeline)
    TlsHandshake,
    /// proxy: upstream Connect SQE in flight (cf. ngx_http_upstream's
    /// connection-establishment phase)
    ProxyConnecting,
    /// proxy: upstream request being sent
    ProxySending,
    /// proxy: upstream response being received
    ProxyReceiving,
    /// fastcgi: responder Connect SQE in flight (cf. the proxy
    /// connection-establishment phase)
    FastcgiConnecting,
    /// fastcgi: request opening being sent
    FastcgiSending,
    /// fastcgi: response being received
    FastcgiReading,
    /// Streaming static-file read in progress (io_uring file-read SQE
    /// in flight — mirrors ngx_http's output filter chain read loop)
    FileReading,
    /// splice zero-copy: file → pipe SQE in flight (mirrors
    /// ngx_sendfile's Linux splice chain — kernel page references
    /// delivered directly, no userspace copy)
    SpliceFile,
    /// splice zero-copy: pipe → client SQE in flight
    SpliceSock,
    /// splice zero-copy: client not writable (EAGAIN) → wait for POLLOUT
    SpliceWait,
    /// proxy streaming forwarding: client write SQE in flight (upstream
    /// reads paused — ping-pong)
    ProxyStreaming,
    /// fastcgi streaming relay: client write SQE in flight (responder
    /// reads paused — ping-pong; mirrors the proxy streaming state)
    FastcgiStreaming,
    /// A write hit EAGAIN (socket buffer full): POLLOUT wait in flight —
    /// the write resumes when the peer drains (cf. ngx_retry_write /
    /// EPOLLOUT; the operation is never dropped on a transient EAGAIN)
    WriteWait,
}

/// Proxy session phase (fine-grained inner state of ProxySession;
/// ConnState is the coarse-grained dispatch key).
#[derive(PartialEq, Eq, Clone, Copy)]
#[allow(dead_code)]
enum ProxyPhase {
    Connecting,
    Sending,
    Receiving,
}

/// TLS session (subset of ngx_http_ssl_module's ssl connection).
///
/// Model: rustls synchronous in-memory state machine driven by
/// io_uring non-blocking fds.
/// - `in_buf`: unconsumed kernel → rustls bytes (CQE data appended;
///   consumed by read_tls)
/// - `out_buf`/`write_off`: pending rustls → kernel bytes (dedicated
///   write SQE during the handshake; after establishment, response
///   ciphertext is sent via the conn.write_buf mechanism)
struct TlsSession {
    /// rustls connection (**shared via Arc<Mutex>** — h2 proxy stream
    /// tasks access the same ServerConnection concurrently with the
    /// conn read path when writing response frames on its behalf;
    /// mutex contention is minimal under the busy single-writer
    /// discipline)
    inner: Arc<Mutex<ServerConnection>>,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    write_off: usize,
    /// Handshake-phase direction (read/write SQEs share user_data —
    /// disambiguated by direction)
    expecting_write: bool,
    /// ClientHello SNI (input to cf. ngx_ssl_get_server_name — parsed
    /// once during the first read; drives SNI server preference after
    /// the handshake completes)
    sni: Option<String>,
}

impl TlsSession {
    /// Advance rustls: consume in_buf (read_tls) → process_new_packets
    /// → produce out_buf when wants_write. Returns whether the
    /// handshake has completed.
    fn pump(&mut self) -> io::Result<bool> {
        let mut rs = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // exit when there is no data to feed (wait for the next network CQE; when wants_read is true
            // idling would cause an infinite loop — cf. read_tls advancing only when data exists)
            if self.in_buf.is_empty() {
                break;
            }
            let mut cursor = std::io::Cursor::new(std::mem::take(&mut self.in_buf));
            let r = rs.read_tls(&mut cursor);
            match r {
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    self.in_buf = cursor.into_inner();
                    if self.in_buf.is_empty() {
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    self.in_buf = cursor.into_inner();
                    return Err(e);
                }
            }
            let pos = cursor.position() as usize;
            self.in_buf = cursor.into_inner();
            self.in_buf.drain(..pos);
            rs.process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if !rs.wants_read() {
                break;
            }
        }
        if rs.wants_write() {
            rs.write_tls(&mut self.out_buf)
                .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))?;
        }
        Ok(!rs.is_handshaking())
    }

    /// Extract decrypted application data (after the handshake
    /// completes; the rustls Reader is non-blocking — WouldBlock = no
    /// plaintext yet, treated as empty).
    fn read_plain(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        let mut rs = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut reader = rs.reader();
        match std::io::Read::read_to_end(&mut reader, out) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

/// Proxy session (minimal subset of `ngx_http_upstream_t`).
///
/// fd lifecycle: created by start_proxy; closed on session Drop
/// (normal-completion / error / server-stop paths all go through Drop
/// — cf. ngx_close_connection).
/// Upstream frame mode for streaming forwarding (mirrors
/// ngx_http_upstream's length/chunked/close three-state delivery).
enum StreamFraming {
    /// Upstream CL: pass through as-is (explicit client CL = total)
    Length { total: usize },
    /// Upstream chunked: incremental decode → re-encode as client chunked
    Chunked(ChunkDecoder),
    /// Upstream connection-close delimiting: forward as-is → client
    /// chunked (EOF-delimited)
    UntilClose,
}

impl StreamFraming {
    /// Whether the client side is chunked-encoded (cf. nginx: unknown
    /// length → chunked)
    fn client_chunked(&self) -> bool {
        matches!(self, StreamFraming::Chunked(_) | StreamFraming::UntilClose)
    }
    /// Total length in Length mode
    fn length(&self) -> Option<usize> {
        match self {
            StreamFraming::Length { total } => Some(*total),
            _ => None,
        }
    }
}

/// Streaming forwarding state (mirrors ngx_http_upstream's copy
/// delivery: upstream body sent to the client directly in chunks, not
/// fully buffered).
struct ProxyStreamState {
    /// Upstream frame mode
    framing: StreamFraming,
    /// Body bytes already forwarded (post-decode semantics — cf. the
    /// body part of r->sent)
    sent: usize,
    /// Finishing flag (terminal block "0 CRLF" in the write buffer;
    /// write complete → finalize)
    finishing: bool,
    version: HttpVersion,
    status: u16,
    /// Filtered response headers (for the finalized log entry)
    headers: Vec<(String, String)>,
    keep_alive: bool,
}

/// Upstream peer metadata (subset of ngx_http_upstream_t's peer
/// retry-decision inputs: carrier of u->peer.tries / cached decisions
/// — shared by the proxy_connect / DnsWait / next retry paths; cf.
/// ngx_http_upstream_test_next, line 2571).
#[derive(Clone)]
struct PeerMeta {
    /// Named upstream group index (None = literal host — no in-group
    /// round-robin)
    upstream_idx: Option<usize>,
    /// Peer budget (cf. u->peer.tries: group = number of servers;
    /// literal host = 1; a reused dead-connection failure of the
    /// error class bumps it by 1 on the caller side — cf.
    /// ngx_http_upstream_next's `peer.cached && ft_type ==
    /// NGX_HTTP_UPSTREAM_FT_ERROR → tries++` gate)
    peer_tries: usize,
    /// Peer choices already consumed (initial 1 = first choice; retry
    /// allowed while attempts <= peer_tries — cf. test_next's tries > 1
    /// threshold)
    attempts: u32,
    /// Resolved target (cf. u->peer's host form; baseline for retry
    /// reconnects)
    target: (String, u16),
    /// Retry policy (cf. ngx_http_upstream_next_upstream decision
    /// inputs — merged product of proxy_next_upstream/_tries/_timeout)
    retry: config::NextUpstreamPolicy,
    /// Selected in-group server index (carrier of the health flag —
    /// None = literal host / not selected)
    server_idx: Option<usize>,
    /// First retryable-failure instant (baseline for the
    /// proxy_next_upstream_timeout budget)
    retry_start: Option<std::time::Instant>,
    /// hash scheduling key value (cf. ngx_http_upstream_hash_module's
    /// parsed key — resolved once by start_proxy and carried through
    /// retries)
    hash_key: Option<Vec<u8>>,
    /// Client address (ip_hash scheduling key — cf.
    /// ngx_http_upstream_ip_hash's sockaddr hash input; sticky reuse
    /// across retries)
    remote_ip: Option<std::net::IpAddr>,
}

/// Peer health state (mirrors ngx_http_upstream_round_robin_peer's
/// fails/available — max_fails/fail_timeout health marking;
/// down_since = last failure instant (cf. peer->checked)).
#[derive(Clone, Default)]
struct PeerHealth {
    /// Consecutive failure count within the window (cf. peer->fails)
    fails: u32,
    /// Last failure instant (None = no failure record; cf. peer->checked)
    down_since: Option<std::time::Instant>,
}

/// Exclusion decision (mirrors get_peer: `peer->down` always excluded;
/// `fails >= max_fails && now - checked <= fail_timeout` window
/// exclusion; window expiry restores selection — keeping fails mirrors
/// nginx semantics).
fn peer_excluded(h: &PeerHealth, s: &UpstreamServer) -> bool {
    if s.down {
        return true;
    }
    if h.fails >= s.max_fails {
        if let Some(t) = h.down_since {
            if t.elapsed() < s.fail_timeout {
                return true;
            }
        }
    }
    false
}

struct ProxySession {
    /// Address referenced by the Connect SQE (stable address inside
    /// the slab Arc heap object; no moves while in flight — the
    /// Connect CQE is the only exit from ProxyConnecting).
    sockaddr: sockaddr_storage,
    sa_len: socklen_t,
    fd: RawFd,
    phase: ProxyPhase,
    /// Upstream response read target — session-owned so the armed Read
    /// SQE's buffer outlives any teardown race: the server's armed_reads
    /// registry holds an Arc clone while the SQE is in flight, so a late
    /// completion (e.g. a slow backend answering after a read timeout
    /// closed the fd) copies into still-live memory instead of freed
    /// heap (cf. the close_fd shutdown-first note).
    read_buf: Arc<[u8]>,
    /// Upstream request pending send (cf. u->request_bufs)
    req_buf: Vec<u8>,
    req_off: usize,
    /// Response accumulation buffer (buffered forwarding path; for the
    /// streaming path see stream_framing)
    resp_buf: Vec<u8>,
    /// Response header parsing (starts once the status line is
    /// complete; cf. u->headers_in)
    hdr_parser: HeadersParser,
    /// Status-line streaming validator (mirrors
    /// ngx_http_parse_status_line's byte-by-byte state machine — an
    /// illegal byte triggers 502 immediately, without waiting for a
    /// complete LF)
    sl_parser: StatusLineParser,
    /// Number of bytes already fed to the streaming validator
    sl_fed: usize,
    status: Option<ParsedStatusLine>,
    /// Status-line consumed length (start of the header block)
    status_consumed: usize,
    headers: Vec<ParsedHeader>,
    hdr_done: bool,
    /// Header-block end offset (including the blank line's terminator)
    hdr_end: usize,
    /// Body framing decision (set once headers are done; mirrors
    /// ngx_http_upstream's length/chunked/connection-close decision)
    body_expect: Option<BodyFraming>,
    /// Client request method (HEAD → no upstream body; cf. header_only)
    method: Method,
    /// upstream keepalive pool key (Some = keepalive from group
    /// config: (host, port, capacity); mirrors
    /// ngx_http_upstream_keepalive_module's pool membership)
    pool_key: Option<(String, u16, usize)>,
    /// Timeout triple (mirrors proxy_connect/read/send_timeout;
    /// armed per phase at each operation registration into the
    /// heartbeat deadline table — cf. the cap semantics between two
    /// adjacent operations)
    timeouts: ProxyTimeouts,
    /// Streaming forwarding state (Some = CL-framing chunked direct
    /// delivery in progress; buffered forwarding kept as the fallback
    /// path)
    stream: Option<ProxyStreamState>,
    /// Peer retry metadata (cf. u->peer.tries/cached — dead-connection
    /// retry decision)
    meta: PeerMeta,
    /// Reused from the keepalive pool (cf. u->peer.cached — basis for
    /// the silent retry of a stale dead-connection failure)
    reused: bool,
}

impl ProxySession {
    /// Close the upstream fd and reset the field to -1 (cf.
    /// ngx_close_connection). Idempotent: a second call is a no-op,
    /// so a manual close at a phase transition can never double-close
    /// a fd number later reused by another open/socket.
    fn close_fd(&mut self) {
        if self.fd >= 0 {
            // shutdown(SHUT_RDWR) before close (cf. ngx_close_connection
            // for the upstream close). The shutdown precedes it because of
            // the io_uring deviation: an armed Read SQE on this fd may
            // still be in flight — the kernel keeps the socket file alive
            // and completes the read when the backend finally responds,
            // possibly seconds after the owning session was torn down.
            // Shutdown wakes the blocked read immediately (best effort:
            // the completion usually lands with EOF instead of a late
            // data copy), and the buffer-lifetime correctness no longer
            // depends on that wake-up: the armed_reads registry holds an
            // Arc of the read target until the read's CQE is observed, so
            // a late data copy lands in still-live memory either way.
            // nginx's epoll model has no armed-kernel-op buffer lifetime
            // issue, so ngx_close_connection closes directly.
            unsafe {
                libc::shutdown(self.fd, libc::SHUT_RDWR);
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

impl Drop for ProxySession {
    fn drop(&mut self) {
        self.close_fd();
    }
}

/// Responder session phase (mirrors the connect → send → read
/// lifecycle of the proxy session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastcgiPhase {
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
struct FastcgiStreamState {
    /// Upstream frame mode
    framing: StreamFraming,
    /// Body bytes already forwarded (post-decode semantics — cf. the
    /// body part of r->sent)
    sent: usize,
    /// Finishing flag (the terminal decision latched by the last
    /// relay advance; write complete → finalize)
    finishing: bool,
    /// END_REQUEST seen (the clean-completion signal)
    end_seen: bool,
    version: HttpVersion,
    status: u16,
    /// Filtered response headers (for the finalized log entry)
    headers: Vec<(String, String)>,
    keep_alive: bool,
}

/// FastCGI responder session (cf. the ngx_http_fastcgi_module's
/// upstream state — the response relays incrementally (streaming) or
/// buffers to END_REQUEST per the eligibility gate; with
/// `fastcgi_keep_conn` the connection is pooled and reused across
/// requests). The protocol layer lives in `crate::fastcgi`; this
/// struct carries the connection lifecycle, the incremental response
/// scanner, the incremental head parse, and the streaming relay state.
struct FastcgiSession {
    /// Address referenced by the Connect SQE (stable address inside
    /// the slab Arc heap object — cf. the ProxySession note).
    sockaddr: sockaddr_storage,
    sa_len: socklen_t,
    fd: RawFd,
    phase: FastcgiPhase,
    /// Upstream response read target — session-owned so the armed Read
    /// SQE's buffer outlives any teardown race (cf. the ProxySession
    /// read_buf note).
    read_buf: Arc<[u8]>,
    /// Assembled request opening (BEGIN_REQUEST + PARAMS + STDIN —
    /// cf. `crate::fastcgi::build_request`).
    req_buf: Vec<u8>,
    req_off: usize,
    /// Incremental record scanner over the response stream (STDOUT
    /// accumulation + END_REQUEST detection).
    scanner: RecordScanner,
    timeouts: ProxyTimeouts,
    /// Connection-pool key (Some = `fastcgi_keep_conn` enabled: the
    /// target identifier the fd is returned to on a clean END_REQUEST
    /// — cf. the proxy's pool_key membership). A pooled connection is
    /// probed alive before reuse (a stale one the responder closed is
    /// dropped in favour of a fresh socket), so no stale-reconnect
    /// state is carried here.
    pool_key: Option<String>,
    /// Incremental head parse of the STDOUT stream (the streaming
    /// relay parses the head during reads so it can start forwarding
    /// before END_REQUEST arrives; the buffered path re-parses the
    /// whole stream with `assemble_response` at completion)
    head: HeadParser,
    /// Streaming relay state (Some = relaying the response to the
    /// client in chunks — mirrors the proxy's `stream` field)
    stream: Option<FastcgiStreamState>,
}

impl FastcgiSession {
    /// shutdown-first close (cf. ProxySession::close_fd — the armed
    /// read may still complete late into the session-owned buffer;
    /// the shutdown wakes it immediately)
    fn close_fd(&mut self) {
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
    fn dummy() -> Box<FastcgiSession> {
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

/// Upstream response header-block end search (mirrors
/// ngx_http_parse_header_line's line-scanning semantics): scan line by
/// line from `from`; on a blank line, return the header-block end
/// position (including the blank line's terminator); CRLF/LF mixed
/// variants both accepted; no complete blank line → None.
fn find_header_end(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    loop {
        // end of this line (position of '\n')
        let p = buf[i..].iter().position(|&b| b == b'\n')?;
        let line_end = i + p;
        // end of line content (CR stripped)
        let mut content_end = line_end;
        if content_end > i && buf[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        if content_end == i {
            // blank line → header block ends (including this line's terminator)
            return Some(line_end + 1);
        }
        i = line_end + 1;
    }
}

/// Proxy response parsing product (aggregate of u->headers_in + buffer).
struct ProxyComplete {
    version: HttpVersion,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Result of advancing proxy parsing.
enum ProxyParseOutcome {
    NeedMore,
    Complete(ProxyComplete),
    BadGateway,
}

/// Chunked request body advancement result (mirrors
/// ngx_http_request_body's chunked-branch terminal states:
/// complete/over-limit/malformed).
enum ChunkedOutcome {
    /// Terminating sequence not reached, keep reading
    Continue,
    /// Terminating sequence complete (body_buf replaced with decoded
    /// bytes)
    Complete,
    /// Accumulated over the limit (cf. NGX_HTTP_REQUEST_ENTITY_TOO_LARGE → 413)
    TooLarge,
    /// chunked format error (cf. 400 Bad Request)
    Malformed,
}

/// HTTP connection object (minimal subset of the `ngx_connection_t` +
/// `ngx_http_request_t` lifecycle).
struct HttpConn {
    fd: RawFd,
    peer: SocketAddr,
    /// Pre-formatted client address string (the `$remote_addr` /
    /// LOG-phase remote address — cf. r->connection->addr_text of
    /// ngx_http_variable_remote_addr; formatted once per connection
    /// instead of once per request).
    peer_str: String,
    /// Accepting listener index (multi-listener — default-server
    /// criterion, cf. nginx's per-addr_conf virtual-server default).
    /// Set by on_accept.
    listener_idx: usize,
    /// keepalive idle waiting (mirrors ngx_http_keepalive's idle timer
    /// semantics: set only during the idle-wait period — cleared as
    /// soon as request activity occurs)
    ka_idle: bool,
    /// Idle timeout duration (taken at accept time from the listener's
    /// default server effective_keepalive_timeout — deviation:
    /// Host-routed server/location-level overrides do not participate;
    /// cf. nginx's per-request loc_conf, deferred to later work)
    ka_timeout: Duration,
    /// client_header_timeout effective duration (taken at accept time
    /// from the listener's default server effective_client_header_timeout
    /// — the same default-server criterion/deviation as ka_timeout)
    ch_timeout: Duration,
    /// Request-wait window end (cf. the client_header_timeout
    /// ngx_add_timer: a fixed window from the arm point — accept (the
    /// first-request / TLS-handshake wait), handshake completion (the
    /// post-handshake request wait), or the first partial read of a
    /// subsequent request cycle; partial data never extends it, cf.
    /// the vendor's `!rev->timer_set` re-arm guards). None = no window
    /// (request complete / idle wait — the KaIdle deadline takes over)
    ch_deadline: Option<Instant>,
    state: ConnState,
    /// Resume target of a `WriteWait` (EAGAIN → POLLOUT wait): the state
    /// the connection returns to when the socket becomes writable
    /// (cf. ngx_retry_write's write-event retry — the pending operation
    /// is re-registered, never dropped)
    write_wait_from: Option<ConnState>,
    /// Read target buffer. No-alias discipline: the state machine does
    /// not access it while the Read SQE is in flight. Task-owned Arc
    /// (same shape as ProxySession::read_buf): the armed_reads registry
    /// retains a clone while the SQE is in flight — a teardown race
    /// (the idle-close path or the h2 sweep dropping the task while
    /// the kernel still holds the buffer pointer) completes into
    /// still-live memory. On the heap: shrinks the slab Task variant
    /// size (clippy large_enum_variant).
    read_buf: Arc<[u8]>,
    parser: RequestParser,
    write_buf: Vec<u8>,
    write_off: usize,
    /// Connection disposition after the response is fully sent
    /// (serve_response decision, cf. keepalive semantics: reuse or
    /// close after writing).
    keep_alive: bool,
    /// access log line (built by apply_response; logged after the
    /// write completes, mirroring ngx_http_log_handler's semantics of
    /// logging in the finalize phase).
    log_line: Option<String>,
    /// Request body phase (timing of ngx_http_discard_request_body:
    /// after headers complete and before the response is sent, drain
    /// the body): Some = the parsed request is staged here and all
    /// subsequently read bytes count toward the body (discard
    /// semantics: counted, not stored; the proxy scenario stores and
    /// forwards — cf. proxy body forwarding).
    pending_request: Option<ParsedRequest>,
    /// Remaining body bytes (0 = no body phase or completed)
    body_left: u64,
    /// Module phase resolution product (cf. ngx_http_request_t
    /// carrying the content handler's decision result): produced by
    /// the phase engine during the request-header completion period
    /// (PREACCESS → CONTENT), consumed once the body is drained —
    /// either a proxy plan or a content response
    pending_plan: Option<ProxyPlan>,
    /// fastcgi resolution product (consumed with the body drain — cf.
    /// pending_plan)
    pending_fastcgi: Option<FastcgiPlan>,
    pending_resp: Option<HttpResponse>,
    /// proxy: body store-and-forward flag (buffered forwarding; static
    /// still discards)
    proxy_body_store: bool,
    /// proxy: body bytes already received (store-and-forward; cf. the
    /// u->request_bufs source; chunked mode: raw chunked bytes
    /// accumulate, decoded once complete)
    body_buf: Vec<u8>,
    /// chunked request body mode (TE: chunked; mirrors
    /// ngx_http_request_body's chunked state machine — fully-buffered
    /// simplification)
    chunked_body: bool,
    /// chunked body accumulation limit (client_max_body_size; cf.
    /// ngx_http_validate_body_size — approximated by the raw
    /// accumulated length; deviation note: nginx uses the decoded
    /// length)
    body_limit: u64,
    /// pipelining trailing bytes (mirrors ngx_http_keepalive_handler:
    /// with batched requests in the same segment, a request's trailing
    /// bytes are kept after it completes — re-fed into the parse
    /// pipeline once the response write completes and the keepalive
    /// transition happens)
    pipeline_buf: Vec<u8>,
    /// proxy session (Some = in the proxy phase; cf.
    /// ngx_http_request_t's upstream field)
    proxy: Option<Box<ProxySession>>,
    /// fastcgi responder session (Some = in the fastcgi phase — cf.
    /// the proxy session field)
    fastcgi: Option<Box<FastcgiSession>>,
    /// TLS session (Some = a listen ssl connection; cf.
    /// ngx_http_ssl_module's ssl field. After the handshake completes,
    /// the plaintext pipeline reuses the Reading/Writing states)
    tls: Option<TlsSession>,
    /// SNI-hit server index (mirrors ngx_http_ssl_servername — the
    /// SNI-hit server becomes the connection's default virtual host;
    /// requests whose Host misses fall back to this server. None = no
    /// SNI / miss)
    sni_server: Option<usize>,
    /// HTTP/2 connection state machine (Some = h2 mode: h2c
    /// prior-knowledge or TLS ALPN h2; mirrors ngx_http_v2_connection_t)
    h2: Option<H2Conn>,
    /// h2c detection: first block already decided (cf. the preface
    /// validation timing)
    h2_checked: bool,
    /// h2c preface partial accumulation (waiting for the <24-byte
    /// prefix)
    h2_pre: Vec<u8>,
    /// Streaming file session (Some = body sent in chunks via io_uring
    /// async reads)
    file_sess: Option<FileSess>,
    /// h2 proxy shared state (created on the first proxy request —
    /// conn/stream task coordination)
    h2_shared: Option<Arc<Mutex<H2Shared>>>,
}

impl HttpConn {
    fn new(fd: RawFd, peer: SocketAddr) -> Self {
        HttpConn {
            fd,
            peer,
            peer_str: peer.ip().to_string(),
            listener_idx: 0,
            ka_idle: false,
            ka_timeout: crate::config::DEFAULT_KEEPALIVE_TIMEOUT,
            ch_timeout: crate::config::DEFAULT_CLIENT_HEADER_TIMEOUT,
            ch_deadline: None,
            state: ConnState::Reading,
            write_wait_from: None,
            read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
            parser: RequestParser::new(),
            write_buf: Vec::new(),
            write_off: 0,
            keep_alive: false,
            log_line: None,
            pending_request: None,
            body_left: 0,
            pending_plan: None,
            pending_fastcgi: None,
            pending_resp: None,
            proxy_body_store: false,
            body_buf: Vec::new(),
            chunked_body: false,
            body_limit: 0,
            pipeline_buf: Vec::new(),
            proxy: None,
            fastcgi: None,
            tls: None,
            sni_server: None,
            h2: None,
            h2_checked: false,
            h2_pre: Vec::new(),
            file_sess: None,
            h2_shared: None,
        }
    }

    /// Body-phase decision (pending_request present and not yet drained)
    fn in_body_phase(&self) -> bool {
        self.pending_request.is_some()
    }
}

impl Drop for HttpConn {
    fn drop(&mut self) {
        // h2 stream task abort (connection closed → in-flight proxy streams no longer write the client fd)
        if let Some(sh) = &self.h2_shared {
            sh.lock()
                .unwrap_or_else(|e| e.into_inner())
                .abort
                .store(true, Ordering::Relaxed);
        }
        // streaming file fd closed (cf. the ngx_http finalize resource cleanup)
        if let Some(f) = self.file_sess.take() {
            unsafe {
                libc::close(f.fd);
            }
        }
        // TLS close_notify (cf. the ngx_ssl_shutdown / SSL_shutdown graceful
        // close): the alert record is enqueued → write_tls produces it → best-effort write to the fd
        // (non-blocking fd: EAGAIN/short-write tolerated — nginx also does not guarantee delivery)
        if let Some(tls) = &mut self.tls {
            let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
            rs.send_close_notify();
            let mut rec = Vec::new();
            if rs.write_tls(&mut rec).is_ok() && !rec.is_empty() {
                let mut off = 0;
                while off < rec.len() {
                    let n = unsafe {
                        libc::write(self.fd, rec[off..].as_ptr() as *const _, rec.len() - off)
                    };
                    if n <= 0 {
                        break;
                    }
                    off += n as usize;
                }
            }
        }
        // cf. ngx_close_connection: the fd is closed when the object is destroyed
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// Streaming file session (mirrors ngx_http's output-filter
/// file-source send loop: read a chunk → write a chunk → read on).
struct FileSess {
    fd: RawFd,
    /// Current read offset (io_uring Read SQE offset)
    offset: u64,
    /// Remaining unsent bytes
    remaining: u64,
    /// Dedicated chunk read buffer (FILE_READ_CAP; heap allocation —
    /// the address stays stable until the session ends, the Read SQE
    /// target discipline). Separate from the client read buffer so the
    /// request-header buffer size (READ_BUF_CAP, nginx
    /// large_client_header_buffers semantics) is untouched.
    read_buf: Box<[u8]>,
    /// Streaming gzip encoder (mirrors ngx_http_gzip_filter's chunked
    /// compression chain — constant memory; when Some, output goes
    /// through chunked framing)
    gzip: Option<GzStream>,
    /// gzip finishing done (trailer queued after the EOF read —
    /// on_write continuation decision)
    gz_done: bool,
    /// splice zero-copy session (mirrors ngx_sendfile's splice chain —
    /// when Some, file content goes straight to the client via kernel
    /// pipe pages, no userspace copy; mutually exclusive with the
    /// gzip/read loop)
    splice: Option<SpliceSess>,
}

/// splice zero-copy session elements (the pipe pair).
///
/// The file offset advances via the **fd's current position**
/// (splice off_in = -1 — mirrors splice(2)'s NULL-off semantics;
/// lseek positions the start when the session is set up. Deviation
/// note: the off_in pointer form is unavailable on some kernels
/// (6.8-series measured to return 0) — the positional form is
/// portable).
struct SpliceSess {
    /// Pipe write end (target of the file → pipe leg)
    pipe_in: RawFd,
    /// Pipe read end (source of the pipe → client leg)
    pipe_out: RawFd,
    /// Bytes pending in the pipe (file → pipe fill amount — the splice
    /// length of the pipe → client leg)
    pending: u32,
}

impl Drop for SpliceSess {
    fn drop(&mut self) {
        // the pipe pair is destroyed with the session (cf. the ngx_close_file resource cleanup; take/
        // drop paths unified)
        unsafe {
            libc::close(self.pipe_in);
            libc::close(self.pipe_out);
        }
    }
}

/// splice chunk length (pipe default capacity 64K — one chunk in
/// flight keeps the pipe from blocking)
const SPLICE_CHUNK: u64 = 65536;

/// gzip output sink (accumulates encoder output — drained after
/// [`GzStream::feed`]; the encoder's zlib state persists across
/// calls).
struct GzSink {
    out: Vec<u8>,
}

impl std::io::Write for GzSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Streaming gzip encoder (chunked-framing output — mirrors the gzip
/// filter's content_length removal + the header filter's
/// Transfer-Encoding: chunked append).
struct GzStream {
    enc: flate2::write::GzEncoder<GzSink>,
}

impl GzStream {
    fn new(level: u32) -> std::io::Result<Self> {
        Ok(Self {
            enc: flate2::write::GzEncoder::new(
                GzSink { out: Vec::new() },
                flate2::Compression::new(level.min(9)),
            ),
        })
    }

    /// Feed a plaintext chunk → chunked-framed compressed output
    /// (empty while the internal buffer is not full — the caller reads
    /// the next chunk).
    fn feed(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        std::io::Write::write_all(&mut self.enc, data)?;
        let out = std::mem::take(&mut self.enc.get_mut().out);
        if out.is_empty() {
            return Ok(out);
        }
        let mut framed = Vec::with_capacity(out.len() + 32);
        framed.extend_from_slice(format!("{:x}\r\n", out.len()).as_bytes());
        framed.extend_from_slice(&out);
        framed.extend_from_slice(b"\r\n");
        Ok(framed)
    }

    /// Finishing (flush + gzip trailer + terminating block
    /// `0\r\n\r\n`).
    fn finish(&mut self) -> std::io::Result<Vec<u8>> {
        self.enc.try_finish()?;
        let out = std::mem::take(&mut self.enc.get_mut().out);
        let mut framed = Vec::with_capacity(out.len() + 32);
        if !out.is_empty() {
            framed.extend_from_slice(format!("{:x}\r\n", out.len()).as_bytes());
            framed.extend_from_slice(&out);
            framed.extend_from_slice(b"\r\n");
        }
        framed.extend_from_slice(b"0\r\n\r\n");
        Ok(framed)
    }
}

/// DNS resolution job (mirrors ngx_resolver's request unit — carried
/// by this project's background thread: `resolver` config → UDP
/// query, unconfigured → system resolver; results are collected via
/// heartbeat polling, deviation noted in docs).
struct DnsJob {
    id: u64,
    host: String,
    port: u16,
}

/// DNS resolution result (**full address list + TTL** — mirrors
/// ngx_resolver's multi-address semantics: caching + round-robin +
/// address-level failover are carried by [`DnsCache`]; TTL =
/// the `valid=` override or the response record TTL, None → cache
/// default [`DNS_CACHE_TTL`]).
struct DnsResult {
    id: u64,
    result: io::Result<(Vec<SocketAddr>, Option<std::time::Duration>)>,
}

/// DNS result cache (mirrors ngx_resolver's TTL caching + multi-address
/// round-robin — a scoped implementation):
/// → TTL: entries expire (**per-entry** — `valid=` override or the
///   response record TTL; default [`DNS_CACHE_TTL`], cf.
///   ngx_resolver's node expired computation)
/// → round-robin: multiple addresses for the same host rotate per
///   request (cf. ngx_resolver's multi-address / upstream RR
///   address-level peers)
/// → failover: address-level peer_tries expansion (cf.
///   ngx_http_upstream_round_robin line 519 `peers->tries =
///   ur->naddrs` — multiple addresses = multiple peer budget; connect
///   failure → the retry mechanism rotates to the next address)
struct DnsCache {
    entries: HashMap<String, (Vec<SocketAddr>, std::time::Instant, std::time::Duration)>,
    /// Round-robin cursor (host → next selection index)
    rr: HashMap<String, usize>,
}

/// DNS cache default TTL (fallback when the response carries no TTL
/// info and `valid=` is unset; cf. ngx_resolver's `r->valid == 0` path
/// with a missing response TTL).
const DNS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

impl DnsCache {
    fn new() -> Self {
        DnsCache {
            entries: HashMap::new(),
            rr: HashMap::new(),
        }
    }

    /// Cache selection (mirrors ngx_resolver's hit path): fresh entry
    /// → round-robin next address + address count (peer_tries budget);
    /// expired/missing → None (the caller dispatches a resolution job).
    fn pick(&mut self, host: &str) -> Option<(SocketAddr, usize)> {
        let (addrs, expires, ttl) = self.entries.get(host)?;
        let (ttl, expires) = (*ttl, *expires);
        if expires.elapsed() >= ttl {
            self.entries.remove(host);
            self.rr.remove(host);
            return None;
        }
        let n = addrs.len();
        let idx = {
            let c = self.rr.entry(host.to_string()).or_insert(0);
            let v = *c % n;
            *c += 1;
            v
        };
        Some((addrs[idx], n))
    }

    /// All fresh addresses for a host (cf. ngx_resolver's cached
    /// address list — the failover candidate source for multi-address
    /// peers). Expired/missing → None.
    fn all_fresh(&self, host: &str) -> Option<Vec<SocketAddr>> {
        let (addrs, expires, ttl) = self.entries.get(host)?;
        if expires.elapsed() >= *ttl {
            return None;
        }
        Some(addrs.clone())
    }

    /// Insert a resolution result into the cache (mirrors
    /// ngx_resolver's add_server/cache write). ttl = the `valid=`
    /// override or the response record TTL (None → default
    /// [`DNS_CACHE_TTL`]).
    fn insert(&mut self, host: &str, addrs: Vec<SocketAddr>, ttl: Option<std::time::Duration>) {
        if addrs.is_empty() {
            return;
        }
        self.entries.insert(
            host.to_string(),
            (
                addrs,
                std::time::Instant::now(),
                ttl.unwrap_or(DNS_CACHE_TTL),
            ),
        );
    }
}

/// Context for a connection awaiting resolution (built artifacts like
/// req_buf are suspended with the connection).
struct DnsWait {
    req_buf: Vec<u8>,
    pool_key: Option<(String, u16, usize)>,
    timeouts: ProxyTimeouts,
    meta: PeerMeta,
}

/// h2 stream task DNS-wait elements (mirrors the ngx_resolve_name_done
/// callback path — stream-task version: after completion, continue
/// with socket/connect; the target host/port is already chosen, peer
/// selection is not rerun).
struct H2DnsWait {
    shared: Arc<Mutex<H2Shared>>,
    stream_id: u32,
    req: ParsedRequest,
    timeouts: ProxyTimeouts,
    upstream_uri: Vec<u8>,
    body: Vec<u8>,
    /// Retry policy (cf. ngx_http_upstream_next classes — gates
    /// connect-level address failover on the DNS path)
    retry: config::NextUpstreamPolicy,
    /// Original proxy_pass host/port (Host header / pool semantics —
    /// cf. $proxy_host)
    pass_host: String,
    pass_port: u16,
    /// Chosen target (named upstream → in-group server; literal →
    /// as-is)
    target_host: String,
    target_port: u16,
}

/// h2 stream task target resolution (IP literals connect directly;
/// hostnames block on resolve — deviation note: stream tasks have no
/// async DNS channel, a thread pool is left for later work).
/// ProxySession dummy (placeholder for pre-failed tasks; fd = -1 →
/// Drop does not close it).
impl ProxySession {
    fn dummy() -> Box<ProxySession> {
        Box::new(ProxySession {
            sockaddr: unsafe { mem::zeroed() },
            sa_len: 0,
            fd: -1,
            phase: ProxyPhase::Sending,
            read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
            req_buf: Vec::new(),
            req_off: 0,
            resp_buf: Vec::new(),
            hdr_parser: HeadersParser::default(),
            sl_parser: StatusLineParser::new(),
            sl_fed: 0,
            status: None,
            status_consumed: 0,
            headers: Vec::new(),
            hdr_done: false,
            hdr_end: 0,
            body_expect: None,
            method: Method::Get,
            pool_key: None,
            timeouts: ProxyTimeouts::default(),
            stream: None,
            meta: PeerMeta {
                upstream_idx: None,
                peer_tries: 1,
                attempts: 1,
                target: (String::new(), 0),
                retry: Default::default(),
                server_idx: None,
                retry_start: None,
                hash_key: None,
                remote_ip: None,
            },
            reused: false,
        })
    }
}

/// Client write-buffer construction for streaming forwarding (mirrors
/// ngx_http_chunked_filter: chunked client framing — each chunk
/// `len CRLF data CRLF`; finishing `0 CRLF` + trailing CRLF). Length
/// pass-through: as-is.
fn stream_frame_buf(out: &[u8], client_chunked: bool, finishing: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(out.len() + 32);
    if client_chunked && !out.is_empty() {
        buf.extend_from_slice(format!("{:x}\r\n", out.len()).as_bytes());
        buf.extend_from_slice(out);
        buf.extend_from_slice(b"\r\n");
    } else {
        buf.extend_from_slice(out);
    }
    if finishing && client_chunked {
        buf.extend_from_slice(b"0\r\n\r\n");
    }
    buf
}

/// upstream weighted round-robin scheduling state (mirrors
/// ngx_http_upstream_round_robin_t: `peers[].{weight,
/// effective_weight, current_weight}` + the `last` cursor; single
/// worker thread → non-atomic mutable state, consistent with nginx's
/// per-cycle RR structure).
struct RrGroup {
    /// current_weight (signed; minus total after selection — cf. the
    /// final step of the ngx algorithm)
    current: Vec<i64>,
    /// effective_weight (initial = weight; incremented per step while
    /// the peer's current ≤ 0, cf. the
    /// `if (peer->effective_weight < peer->weight) ++` branch)
    effective: Vec<i64>,
    /// last: index of the most recently selected peer (next scan starts
    /// at last % n)
    last: usize,
}

impl RrGroup {
    fn new(servers: &[UpstreamServer]) -> Self {
        RrGroup {
            current: vec![0; servers.len()],
            effective: servers.iter().map(|s| s.weight as i64).collect(),
            last: 0,
        }
    }
}

/// Weighted round-robin selection (mirrors the core loop of
/// `ngx_http_upstream_get_round_robin_peer`:
/// `for (; peer->current_weight <= 0; peer = next) {
/// peer->current_weight += peer->effective_weight; ... }
/// peer->current_weight -= total;`). All weights are ≥ 1 (validated at
/// config time), so the loop always terminates.
fn rr_pick(weights: &[u32], st: &mut RrGroup) -> usize {
    let total: i64 = weights.iter().map(|&w| w as i64).sum();
    let n = weights.len();
    let mut i = st.last % n;
    loop {
        if st.current[i] > 0 {
            break;
        }
        st.current[i] += st.effective[i];
        if st.effective[i] < weights[i] as i64 {
            st.effective[i] += 1;
        }
        i = (i + 1) % n;
    }
    st.current[i] -= total;
    st.last = i;
    i
}

/// A cross-thread stop handle.
pub struct ServerHandle {
    stop: Arc<AtomicBool>,
}

impl ServerHandle {
    /// Request the server to exit (effective on the next heartbeat,
    /// delay <= HEARTBEAT_MS).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct HttpServer {
    ring: EventLoop,
    slab: Slab<Task>,
    /// Listening socket list (multi-listener — mirrors
    /// ngx_open_listening_sockets' cycle->listening array; index ↔
    /// Task::Accept(i) ↔ same index in accept_ctxs/accept_cookies/
    /// tls_listeners)
    listeners: Vec<Listener>,
    /// Vec element addresses are stable (no push/realloc after
    /// construction — SQE addr pointer discipline, cf. the original
    /// single accept_ctx Box semantics)
    accept_ctxs: Vec<AcceptCtx>,
    /// Heartbeat timespec: **must live on the heap** (lifetime
    /// discipline, see echo.rs).
    heartbeat_ts: Box<Timespec>,
    config: Arc<HttpConfig>,
    /// Module registry (assembly entry — mirrors ngx_modules[]: decides
    /// directive availability and phase behavior; adding/removing
    /// modules adds/removes features)
    registry: ModuleRegistry,
    stop: Arc<AtomicBool>,
    running: bool,
    /// QUIT graceful drain (mirrors ngx_exiting: intermediate state
    /// that stops accepting + closes idle keepalive connections + waits
    /// for in-flight connections to finish before exiting)
    draining: bool,
    /// Synchronous write fast-path nesting depth (pipelined re-feed
    /// recursion bound — see commit_write / SYNC_WRITE_DEPTH_MAX)
    sync_write_depth: u32,
    /// WINCH noaccept (mirrors ngx_noaccepting: stop accepting new
    /// connections while serving in-flight ones as usual — the old
    /// worker yields to the new generation during the USR2 upgrade
    /// flow)
    noaccept: bool,
    /// Per-worker connection cap (worker_connections directive; cf.
    /// ngx_cycle->connection_n. 0 = unlimited — test default)
    max_connections: usize,
    /// DNS async resolution (mirrors ngx_resolver: carried by a
    /// background thread — the `resolver` directive config → UDP
    /// query, unconfigured → system resolver; results are collected
    /// via heartbeat polling — deviation note: not event-driven
    /// wakeup, latency ≤ heartbeat period 100ms)
    dns_tx: mpsc::Sender<DnsJob>,
    dns_rx: mpsc::Receiver<DnsResult>,
    /// DNS result cache (TTL + multi-address round-robin — mirrors
    /// ngx_resolver)
    dns_cache: DnsCache,
    dns_seq: u64,
    /// Connections suspended awaiting resolution (mirrors ngx_resolver's
    /// waiting queue; not in the slab — no fd, no SQE)
    dns_waiters: HashMap<u64, (HttpConn, DnsWait)>,
    /// h2 stream task DNS-wait table (mirrors ngx_resolver's waiting
    /// queue — stream-task version)
    h2_dns_waiters: HashMap<u64, H2DnsWait>,
    accept_cookies: Vec<Cookie>,
    /// Heartbeat-driven timeout deadlines (replaces the former
    /// per-request one-shot Timeout SQEs — see [`DeadlineKind`]):
    /// keepalive idle + proxy/h2 upstream phase deadlines, scanned
    /// once per heartbeat
    deadlines: DeadlineTable,
    /// Phase counter of the h2 idle sweep (every 10 heartbeats ≈ 1 s —
    /// the cadence amortizes the slab scan cost)
    idle_sweep_phase: u32,
    heartbeat_cookie: Cookie,
    signal_cookie: Cookie,
    /// access log file (mirrors ngx_http_log_module's opened log;
    /// None = unconfigured or failed to open).
    log_file: Option<std::fs::File>,
    /// Log buffer (mirrors nginx buffer=4k/64k: write when full;
    /// heartbeat flush as a fallback).
    log_buf: Vec<u8>,
    /// upstream weighted round-robin scheduling state (index =
    /// config.upstreams subscript; mirrors
    /// ngx_http_upstream_round_robin_t. Single worker thread →
    /// non-atomic mutable state, consistent with nginx's per-cycle RR
    /// structure)
    rr_state: Vec<RrGroup>,
    /// Peer health state ([upstream_idx][server_idx] — max_fails/
    /// fail_timeout health marking; mirrors ngx_http_upstream_round_robin
    /// peer fails/available)
    peer_health: Vec<Vec<PeerHealth>>,
    /// upstream idle connection pool (key (host, port); mirrors
    /// ngx_http_upstream_keepalive_module's queue. Reusing a stale
    /// dead connection fails → proxy_can_retry/proxy_retry_next
    /// reconnects silently — mirrors the cached retry path of
    /// ngx_http_upstream_test_next/next)
    upstream_pool: HashMap<(String, u16), Vec<RawFd>>,
    /// FastCGI responder idle-connection pool (key: the target
    /// identifier "tcp:host:port" / "unix:/path"; mirrors the upstream
    /// keepalive queue but keyed by string because a single-target
    /// `fastcgi_pass` has no host/port pair to key on. Engaged only
    /// with `fastcgi_keep_conn`; a reused stale connection fails → the
    /// silent reconnect path retries once — cf. the proxy pool).
    fastcgi_pool: HashMap<String, Vec<RawFd>>,
    /// In-flight upstream read retention: armed Read SQE cookie → an
    /// Arc clone of its target buffer. The entry is removed when the
    /// read's CQE is observed (real completion) or when a stale CQE on
    /// that cookie reaches dispatch (the task is gone, but the kernel
    /// may still write a late completion into the buffer — the Arc
    /// keeps it alive until then). Cookie uniqueness holds because any
    /// slab re-insert bumps the generation (cf. the slab docs).
    armed_reads: HashMap<Cookie, Arc<[u8]>>,
    /// TLS server config (per listener: decided by the ssl flag of the
    /// first server declared for that address; mirrors
    /// ngx_http_ssl_module — nginx's ssl is a listen-socket-level flag,
    /// this project groups by server.listen. Deviation: mixed
    /// ssl/non-ssl on the same address takes the first server)
    tls_listeners: Vec<Option<Arc<rustls::ServerConfig>>>,
    /// Per-listener default server index (the first server declared for
    /// that address — mirrors nginx's per-addr_conf default_server;
    /// criterion when Host misses, mirroring ngx_http_find_virtual_server's
    /// DECLINED fallback)
    default_server_idx: Vec<usize>,
    /// Per-listener server groups (global server indices sharing each
    /// listener address — mirrors the nginx per-addr_conf virtual_names
    /// trees: Host/SNI name matching is scoped to the accepting
    /// listener's group)
    listener_groups: Vec<Vec<usize>>,
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        // idle upstream connections closed with the server (cf. the connection cleanup path)
        for fds in self.upstream_pool.values() {
            for &fd in fds {
                unsafe {
                    libc::close(fd);
                }
            }
        }
        // idle FastCGI responder connections closed with the server too
        for fds in self.fastcgi_pool.values() {
            for &fd in fds {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
}

/// access log buffer threshold (mirrors ngx_http_log_module's default
/// buffer 4k/64k starting at 4k semantics).
const LOG_BUFFER_CAP: usize = 4096;

/// Per-listener default server index (aligned with the listeners
/// construction order; each `:0` ephemeral declaration is independent
/// — same bind dedup rule). Default is the first server declared for
/// that address; the `default_server` flag takes precedence (mirrors
/// ngx_http.c 1305-1317 `addr[i].default_server = cscf` — the flagged
/// server replaces the declaration-order default; duplicate flags are
/// already a config-time error).
fn compute_default_server_idx(servers: &[crate::config::ServerConfig]) -> Vec<usize> {
    let mut idx: Vec<usize> = Vec::new();
    for (i, s) in servers.iter().enumerate() {
        if s.listen.port() == 0 || !idx.iter().any(|&d| servers[d].listen == s.listen) {
            idx.push(i);
        }
    }
    let mut updates: Vec<(usize, usize)> = Vec::new();
    for (slot, &d) in idx.iter().enumerate() {
        let addr = servers[d].listen;
        if servers[d].default_server || addr.port() == 0 {
            continue; // already a flagged server; ephemeral declarations are independent, no crossing
        }
        if let Some(f) = servers
            .iter()
            .position(|s| s.listen == addr && s.default_server)
        {
            updates.push((slot, f));
        }
    }
    for (slot, f) in updates {
        idx[slot] = f;
    }
    idx
}

/// Per-listener server groups (aligned with the listeners construction
/// order — the same bind dedup rule as compute_default_server_idx:
/// each `:0` ephemeral declaration is an independent listener; equal
/// non-zero addresses share one slot). Mirrors the nginx per-addr_conf
/// server sets — the virtual_names trees ngx_http_find_virtual_server /
/// ngx_http_ssl_servername search.
fn compute_listener_groups(servers: &[crate::config::ServerConfig]) -> Vec<Vec<usize>> {
    let mut groups: Vec<(SocketAddr, Vec<usize>)> = Vec::new();
    for (i, s) in servers.iter().enumerate() {
        if s.listen.port() == 0 {
            groups.push((s.listen, vec![i]));
        } else if let Some((_, g)) = groups.iter_mut().find(|g| g.0 == s.listen) {
            g.push(i);
        } else {
            groups.push((s.listen, vec![i]));
        }
    }
    groups.into_iter().map(|(_, g)| g).collect()
}

impl HttpServer {
    /// Bind all listen addresses (deduplicated, in server declaration
    /// order — mirrors the listening array of
    /// ngx_open_listening_sockets; multiple servers on one address
    /// share a socket, distinguished by Host/SNI routing).
    pub fn bind(config: Arc<HttpConfig>) -> io::Result<Self> {
        let mut addrs: Vec<SocketAddr> = Vec::new();
        for s in &config.servers {
            // multiple servers on the same address share a socket (Host/SNI routing); :0 is
            // ephemeral (an independent socket per declaration — test scenario)
            if s.listen.port() == 0 || !addrs.contains(&s.listen) {
                addrs.push(s.listen);
            }
        }
        let mut listeners = Vec::with_capacity(addrs.len());
        for a in &addrs {
            listeners.push(Listener::bind(*a)?);
        }
        Self::with_listeners_for(config, listeners, default_registry())
    }

    /// Construct from pre-bound listeners (single-listener
    /// convenience entry — master/worker fork inheritance and
    /// tests; for multiple listeners use [`Self::with_listeners`]).
    pub fn with_listener(config: Arc<HttpConfig>, listener: Listener) -> io::Result<Self> {
        Self::with_listeners(config, vec![listener])
    }

    /// Construct from a list of pre-bound listeners (mirrors the
    /// ngx_open_listening_sockets inheritance path — after the
    /// master binds, worker children hold the same set of listen
    /// fds).
    pub fn with_listeners(config: Arc<HttpConfig>, listeners: Vec<Listener>) -> io::Result<Self> {
        Self::with_listeners_for(config, listeners, default_registry())
    }

    /// Construct with a custom module registry (**assembly entry
    /// point** — mirrors the ngx_modules[] selection: adding or
    /// removing modules changes the available directives and phase
    /// behavior; pair with `parse_http_with` on the config side).
    pub fn with_modules(
        config: Arc<HttpConfig>,
        listener: Listener,
        registry: ModuleRegistry,
    ) -> io::Result<Self> {
        Self::with_modules_listeners(config, vec![listener], registry)
    }

    /// Custom registry + multiple listeners.
    pub fn with_modules_listeners(
        config: Arc<HttpConfig>,
        listeners: Vec<Listener>,
        registry: ModuleRegistry,
    ) -> io::Result<Self> {
        Self::with_listeners_for(config, listeners, registry)
    }

    fn with_listeners_for(
        config: Arc<HttpConfig>,
        listeners: Vec<Listener>,
        registry: ModuleRegistry,
    ) -> io::Result<Self> {
        // DNS resolution thread (cf. the simplified single-threaded ngx_resolver): the
        // `resolver` directive configured → UDP queries (a subset of ngx_resolver.c,
        // crates/ngx-http/src/dns.rs) run in the background; not configured → system
        // resolver getaddrinfo fallback (deviation note: nginx reports "no resolver
        // defined" for dynamic names without a resolver; this project keeps system
        // resolution compatibility). Deviation note: the resolver directive group is
        // resolvable at three levels, but execution uses the http(main)-level config
        // snapshot (simplification of the nginx per-conf resolver instance — single worker thread).
        let dns_resolver = config.resolver.clone().unwrap_or_default();
        let dns_timeout = config
            .resolver_timeout
            .unwrap_or(std::time::Duration::from_secs(30));
        let (dns_tx, dns_rx) = mpsc::channel::<DnsJob>();
        let (res_tx, dns_rx_srv) = mpsc::channel::<DnsResult>();
        std::thread::Builder::new()
            .name("dns-resolver".to_string())
            .spawn(move || {
                for job in dns_rx {
                    // collect all addresses (cf. the ngx_resolver multi-address semantics —
                    // the first-address truncation is replaced by DnsCache rotation); TTL =
                    // the `valid=` override or the response record TTL
                    let result = if dns_resolver.servers.is_empty() {
                        (job.host.as_str(), job.port)
                            .to_socket_addrs()
                            .map(|addrs| (addrs.collect(), None))
                    } else {
                        crate::dns::resolve(
                            &dns_resolver.servers,
                            &job.host,
                            job.port,
                            dns_resolver.ipv4,
                            dns_resolver.ipv6,
                            dns_timeout,
                            dns_resolver.valid,
                        )
                    };
                    if res_tx.send(DnsResult { id: job.id, result }).is_err() {
                        break; // the server was dropped
                    }
                }
            })
            .map_err(|e| io::Error::other(format!("dns thread: {}", e)))?;

        let ring = EventLoop::new()?;
        let mut slab = Slab::new();
        let heartbeat_cookie = slab.insert(Task::Heartbeat);

        // signal task: signalfd + read buffer (cf. the ngx_signal_process read loop)
        let watcher = SignalWatcher::new(&WORKER_SIGNAL_SET)?;
        let signal_cookie = slab.insert(Task::Signal(SignalTask {
            watcher,
            info: UnsafeCell::new(unsafe { mem::zeroed() }),
        }));

        // access log open (cf. the ngx_http_log_module log open;
        // tolerant failure: warn and disable, the server keeps running)
        let log_file = match &config.access_log {
            Some(cfg) => match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&cfg.path)
            {
                Ok(f) => Some(f),
                Err(e) => {
                    ngx_core::ngx_warn!(
                        "access_log: cannot open '{}': {} (disabled)",
                        cfg.path.display(),
                        e
                    );
                    None
                }
            },
            None => None,
        };

        // upstream weighted round-robin scheduling state (cf. the ngx_http_upstream_round_robin
        // initialization: effective_weight = weight, current_weight = 0)
        let rr_state: Vec<RrGroup> = config
            .upstreams
            .iter()
            .map(|u| RrGroup::new(&u.servers))
            .collect();
        // peer health state initialization (all-available start — cf. the round_robin peer
        // fails=0/available=1)
        let peer_health: Vec<Vec<PeerHealth>> = config
            .upstreams
            .iter()
            .map(|u| vec![PeerHealth::default(); u.servers.len()])
            .collect();

        // per-listener default server index (cf. compute_default_server_idx)
        let default_server_idx = compute_default_server_idx(&config.servers);
        // per-listener server groups (the same dedup rule — slot order
        // aligns with the listener order)
        let listener_groups = compute_listener_groups(&config.servers);
        // TLS server config (cf. ngx_http_ssl_module: SNI multi-cert selection
        // via [`build_sni_tls_config`] — server_name exact/wildcard matching +
        // default fallback. Built per listener (cf. ngx_http_ssl_servername's
        // per-addr_conf certificate lookup: a listener's resolver only knows
        // its own group's server_names — a cross-listener SNI falls back to
        // this listener's default cert). Load-failure tolerance: warn and run
        // plaintext — cf. the nginx config-time error, simplification kept).
        // Grouped per listener: the first declaring server's ssl flag decides
        // (listener index ↔ deduped server declaration order — bind/master
        // construction order consistent)
        let tls_listeners: Vec<Option<Arc<rustls::ServerConfig>>> = default_server_idx
            .iter()
            .enumerate()
            .map(|(slot, &i)| match config.servers[i].ssl {
                true => match build_sni_tls_config(
                    listener_groups[slot].iter().map(|&j| &config.servers[j]),
                ) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        ngx_core::ngx_warn!(
                            "ssl: cannot load cert/key: {} (plaintext fallback)",
                            e
                        );
                        None
                    }
                },
                false => None,
            })
            .collect();

        let n = listeners.len();
        let mut accept_ctxs = Vec::with_capacity(n);
        let mut accept_cookies = Vec::with_capacity(n);
        for i in 0..n {
            accept_ctxs.push(AcceptCtx {
                addr: unsafe { mem::zeroed() },
                len: mem::size_of::<sockaddr_storage>() as socklen_t,
            });
            accept_cookies.push(slab.insert(Task::Accept(i)));
        }

        let mut srv = HttpServer {
            ring,
            slab,
            listeners,
            accept_ctxs,
            heartbeat_ts: Box::new(Duration::from_millis(HEARTBEAT_MS).into()),
            config,
            registry,
            stop: Arc::new(AtomicBool::new(false)),
            running: false,
            draining: false,
            sync_write_depth: 0,
            noaccept: false,
            max_connections: 0,
            dns_tx,
            dns_rx: dns_rx_srv,
            dns_cache: DnsCache::new(),
            dns_seq: 0,
            dns_waiters: HashMap::new(),
            h2_dns_waiters: HashMap::new(),
            accept_cookies,
            deadlines: DeadlineTable::new(),
            heartbeat_cookie,
            signal_cookie,
            log_file,
            log_buf: Vec::new(),
            rr_state,
            peer_health,
            upstream_pool: HashMap::new(),
            fastcgi_pool: HashMap::new(),
            armed_reads: HashMap::new(),
            idle_sweep_phase: 0,
            tls_listeners,
            default_server_idx,
            listener_groups,
        };

        for i in 0..srv.listeners.len() {
            srv.register_accept(i);
        }
        srv.register_heartbeat();
        srv.register_signal(srv.signal_cookie);
        Ok(srv)
    }

    /// Default server index for the connection's listener (mirrors
    /// nginx's per-addr_conf default — fallback when Host misses).
    fn default_idx_for(&self, conn: &HttpConn) -> usize {
        // SNI server preference (cf. ngx_http_ssl_servername — the SNI-hit
        // server takes priority over the listener default)
        if let Some(i) = conn.sni_server {
            return i.min(self.config.servers.len() - 1);
        }
        self.default_server_idx
            .get(conn.listener_idx)
            .copied()
            .unwrap_or(0)
    }

    /// The servers sharing a listener (cf. the nginx per-addr_conf
    /// virtual_names scoping — ngx_http_find_virtual_server /
    /// ngx_http_ssl_servername search `hc->addr_conf->virtual_names`, so
    /// another listener's server_name can never capture this connection).
    /// Out-of-range index → empty (the scoped finder falls back to the
    /// default server).
    fn listener_group(&self, listener_idx: usize) -> &[usize] {
        self.listener_groups
            .get(listener_idx)
            .map_or(&[], |g| g.as_slice())
    }

    /// The actual listening address (for the `:0` port scenario,
    /// used by integration tests — the first listener).
    pub fn local_addr(&self) -> SocketAddr {
        self.listeners[0].addr
    }

    /// All actual listening addresses (multi-listener — used by
    /// integration tests).
    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.listeners.iter().map(|l| l.addr).collect()
    }

    /// Set the per-worker connection limit (the
    /// `worker_connections` directive; mirrors the connection_n
    /// check in ngx_get_connection). 0 = unlimited.
    pub fn set_connection_limit(&mut self, n: usize) {
        self.max_connections = n;
    }

    /// Current active connection count (slab total minus persistent
    /// tasks; includes DNS-suspended connections — mirrors
    /// ngx_get_connection's counting semantics).
    fn active_connections(&self) -> usize {
        self.slab
            .len()
            .saturating_sub(PERSISTENT_TASKS_BASE + self.listeners.len())
            + self.dns_waiters.len()
            + self.h2_dns_waiters.len()
    }

    /// Take a cross-thread stop handle.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle {
            stop: self.stop.clone(),
        }
    }

    /// Run the event loop until stopped (mirrors the worker main
    /// loop of `ngx_process_events_and_timers`).
    pub fn run(&mut self) -> io::Result<()> {
        self.running = true;
        while self.running {
            // two phases: poll collects CQEs (ending the ring mutable borrow) → dispatch
            // EINTR retry (cf. the nginx signal-safe loop semantics): a blocking
            // io_uring_enter interrupted by a signal (or a tracer attach) must
            // not kill the worker — handled signals are delivered through the
            // signalfd task, so the interruption carries no state here
            let events = loop {
                match self.ring.poll(1) {
                    Ok(events) => break events,
                    Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                    Err(e) => return Err(e),
                }
            };
            for (res, ud) in events {
                self.dispatch(res, ud);
            }
        }
        self.flush_log();
        Ok(())
    }

    // ---- access log (cf. the ngx_http_log_module buffered write semantics) ----

    /// Write when the buffer is full (mirrors ngx_http_log_module's
    /// buffer/flush).
    fn log_line_to_buf(&mut self, line: &str) {
        if self.log_file.is_none() {
            return;
        }
        self.log_buf.extend_from_slice(line.as_bytes());
        self.log_buf.push(b'\n');
        if self.log_buf.len() >= LOG_BUFFER_CAP {
            self.flush_log();
        }
    }

    fn flush_log(&mut self) {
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
    fn reopen_logs(&mut self) {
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

    // ---- SQE registration ----

    /// Register the accept SQE (**single-shot chained**; see echo.rs
    /// for the kernel 6.8 ABI pitfall). Registers the accept SQE for
    /// listener `idx` (single-shot chained — mirrors re-registration
    /// after ngx_event_accept completes; each listener has its own
    /// AcceptCtx/cookie, mirroring the ngx_open_listening_sockets
    /// array).
    fn register_accept(&mut self, idx: usize) {
        let ctx = &mut self.accept_ctxs[idx];
        let addr_ptr = &mut ctx.addr as *mut sockaddr_storage as *mut sockaddr;
        let len_ptr = &mut ctx.len as *mut socklen_t;
        let fd = self.listeners[idx].fd();
        let cookie = self.accept_cookies[idx];
        let sqe = opcode::Accept::new(Fd(fd), addr_ptr, len_ptr)
            .build()
            .user_data(cookie);
        // SAFETY: accept_ctxs element addresses are stable (no push/realloc after Vec construction)
        // and they live until the server drops.
        assert!(
            unsafe { self.ring.push(sqe) },
            "accept SQE push 失败（ring 不可用——push 自带满队恢复）"
        );
    }

    fn register_heartbeat(&mut self) {
        // count=0 + MULTISHOT: infinite periodic repetition (the kernel rearms automatically)
        let sqe = ngx_event::timer::periodic(&self.heartbeat_ts, 0, self.heartbeat_cookie);
        // SAFETY: heartbeat_ts is a Box heap object with a stable address living until the server drops.
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// Register the signalfd read (mirrors ngx_signal_process: one
    /// siginfo per read).
    fn register_signal(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, info_ptr) = match &*task {
            Task::Signal(s) => (s.watcher.fd(), s.info.get() as *mut u8),
            _ => return,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), info_ptr, mem::size_of::<signalfd_siginfo>() as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the info buffer lives in the slab Arc heap object; no-alias: while Read is in flight
        // the state machine does not touch info (on_signal reads only after the CQE).
        unsafe {
            self.ring.push(sqe);
        };
    }

    fn register_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf, keep, ch_window) = match &*task {
            Task::Conn(c) => (
                c.fd,
                c.read_buf.as_ptr() as *mut u8,
                c.read_buf.clone(),
                c.ch_deadline,
            ),
            _ => return,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the target buffer is Arc-owned by the connection and
        // kept alive by the armed_reads entry below until the read's CQE
        // is observed — a late completion (the idle-close path or the
        // h2 sweep dropping the task while the SQE is pending) writes
        // into still-live memory (cf. register_proxy_read).
        self.armed_reads.insert(cookie, keep);
        unsafe {
            self.ring.push(sqe);
        };
        // client_header window: re-arm under the fresh cookie while live
        // (cf. the ngx_add_timer one-shot semantics — the fixed window
        // end lives on the conn, partial data never extends it)
        if let Some(d) = ch_window {
            let remaining = d.saturating_duration_since(Instant::now());
            self.arm_deadline(cookie, remaining, DeadlineKind::ClientHeader);
        }
    }

    fn register_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => {
                let buf = &c.write_buf[c.write_off..];
                (c.fd, buf.as_ptr(), buf.len())
            }
            _ => return,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the write_buf Vec heap address is stable; while the Writing state is in flight no code
        // modifies or reallocates write_buf (state-machine guarantee).
        unsafe {
            self.ring.push(sqe);
        };
    }

    // ---- proxy SQE registration ----

    /// Upstream Connect SQE (mirrors ngx_event_connect_peer).
    /// io-uring 0.7.17 Connect ABI: addr/addrlen (the port lives inside
    /// the sockaddr, cf. sockaddr_in.sin_port in network byte order).
    fn register_proxy_connect(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => match c.proxy.as_ref() {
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
            Task::Conn(c) => c.proxy.as_ref().map(|s| s.timeouts.connect),
            _ => None,
        };
        drop(task);
        let sqe = opcode::Connect::new(Fd(fd), ptr, len)
            .build()
            .user_data(cookie);
        // SAFETY: the sockaddr lives inside the slab Arc heap object (stable address);
        // while ProxyConnecting is in flight no code moves/rebuilds the object — the Connect
        // CQE is the only exit of that phase.
        unsafe {
            self.ring.push(sqe);
        };
        // connect deadline arm (cf. proxy_connect_timeout)
        if let Some(d) = timeout {
            self.arm_deadline(cookie, d, DeadlineKind::ProxyConnect);
        }
    }

    /// Upstream request write SQE (re-submits the partial-write
    /// remainder, cf. ngx_write_chain).
    fn register_proxy_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => match c.proxy.as_ref() {
                Some(s) => {
                    let buf = &s.req_buf[s.req_off..];
                    (s.fd, buf.as_ptr(), buf.len())
                }
                None => return,
            },
            _ => return,
        };
        let timeout = match &*task {
            Task::Conn(c) => c.proxy.as_ref().map(|s| s.timeouts.send),
            _ => None,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the req_buf heap address is stable; no modification while ProxySending is in flight
        // (state-machine guarantee: req_off advances / phases switch only after the CQE).
        unsafe {
            self.ring.push(sqe);
        };
        // send deadline arm (cf. proxy_send_timeout: the cap between two adjacent write ops)
        if let Some(d) = timeout {
            self.arm_deadline(cookie, d, DeadlineKind::ProxySend);
        }
    }

    /// Upstream response read SQE (target: the session-owned read buffer,
    /// retained via armed_reads until the CQE is observed — cf.
    /// ProxySession::read_buf).
    fn register_proxy_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf, keep) = match &*task {
            Task::Conn(c) => match c.proxy.as_ref() {
                Some(s) => (s.fd, s.read_buf.as_ptr() as *mut u8, s.read_buf.clone()),
                None => return,
            },
            _ => return,
        };
        let timeout = match &*task {
            Task::Conn(c) => c.proxy.as_ref().map(|s| s.timeouts.read),
            _ => None,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the target buffer is Arc-owned by the proxy session and
        // kept alive by the armed_reads entry below until the read's CQE
        // is observed — a late completion (teardown race) writes into
        // still-live memory.
        self.armed_reads.insert(cookie, keep);
        unsafe {
            self.ring.push(sqe);
        };
        // read deadline arm (cf. proxy_read_timeout: the cap between two adjacent reads)
        if let Some(d) = timeout {
            self.arm_deadline(cookie, d, DeadlineKind::ProxyRead);
        }
    }

    // ---- heartbeat-driven deadline machinery (replaces the former
    // per-request one-shot Timeout SQEs — cf. the DeadlineKind comment) ----

    /// Arm a deadline for the task at `cookie` (mirrors ngx_add_timer:
    /// re-armed at every operation registration; the previous entry —
    /// if any — is replaced).
    fn arm_deadline(&mut self, cookie: Cookie, d: Duration, kind: DeadlineKind) {
        self.deadlines.arm(cookie, d, kind);
    }

    /// Slab remove + deadline purge (mirrors ngx_del_timer at task
    /// teardown: every handler re-inserts under a fresh cookie after
    /// the remove, so purging here keeps the table bounded by live
    /// tasks instead of accumulating per-request entries).
    fn remove_task(&mut self, cookie: Cookie) -> Option<Arc<Task>> {
        self.deadlines.purge(cookie);
        self.slab.remove(cookie)
    }

    /// Heartbeat deadline scan (mirrors the ngx timer-wheel expiry
    /// pass — heartbeat-driven simplification: dispatch latency ≤ the
    /// heartbeat period, the same deviation class as the DNS-polling
    /// and stop-signal paths). Expired entries are validated against
    /// the live task and dispatched as ETIME into the existing timeout
    /// handlers (the 504/retry branches unchanged).
    fn check_timeouts(&mut self) {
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
    fn fire_deadline(&mut self, cookie: Cookie, kind: DeadlineKind) {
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

    // ---- CQE dispatch ----

    fn dispatch(&mut self, res: i32, ud: u64) {
        // check the type first (immutable borrow), then call the &mut self method (NLL ends the borrow)
        #[derive(PartialEq, Eq)]
        enum Action {
            Accept,
            Heartbeat,
            Signal,
            Read,
            Write,
            Tls,
            ProxyConnect,
            ProxyWrite,
            ProxyRead,
            FastcgiConnect,
            FastcgiWrite,
            FastcgiRead,
            FileRead,
            SpliceFile,
            SpliceSock,
            SpliceWait,
            WriteWait,
            ProxyStreamWrite,
            FastcgiStreamWrite,
            H2Stream,
        }
        let action = match self.slab.get(ud) {
            Some(t) => match &*t {
                Task::Accept(_) => Action::Accept,
                Task::H2Stream(_) => Action::H2Stream,
                Task::Heartbeat => Action::Heartbeat,
                Task::Signal(_) => Action::Signal,
                Task::Conn(c) => match c.state {
                    ConnState::Reading => Action::Read,
                    ConnState::Writing => Action::Write,
                    ConnState::TlsHandshake => Action::Tls,
                    ConnState::ProxyConnecting => Action::ProxyConnect,
                    ConnState::ProxySending => Action::ProxyWrite,
                    ConnState::ProxyReceiving => Action::ProxyRead,
                    ConnState::FastcgiConnecting => Action::FastcgiConnect,
                    ConnState::FastcgiSending => Action::FastcgiWrite,
                    ConnState::FastcgiReading => Action::FastcgiRead,
                    ConnState::FileReading => Action::FileRead,
                    ConnState::SpliceFile => Action::SpliceFile,
                    ConnState::SpliceSock => Action::SpliceSock,
                    ConnState::SpliceWait => Action::SpliceWait,
                    ConnState::WriteWait => Action::WriteWait,
                    ConnState::ProxyStreaming => Action::ProxyStreamWrite,
                    ConnState::FastcgiStreaming => Action::FastcgiStreamWrite,
                },
            },
            // stale cookie (generation mismatch): ignore — but reap the
            // armed-read retention entry when this stale CQE belongs to an
            // in-flight upstream read (its buffer can be freed only once
            // the kernel is done writing to it — this CQE is that moment)
            None => {
                self.armed_reads.remove(&ud);
                return;
            }
        };
        match action {
            Action::Accept => self.on_accept(res, ud),
            Action::Heartbeat => self.on_heartbeat(res),
            Action::Signal => self.on_signal(res, ud),
            Action::Read => self.on_read(res, ud),
            Action::Write => self.on_write(res, ud),
            Action::Tls => self.on_tls_handshake(res, ud),
            Action::ProxyConnect => self.on_proxy_connect(res, ud),
            Action::ProxyWrite => self.on_proxy_write(res, ud),
            Action::FastcgiConnect => self.on_fastcgi_connect(res, ud),
            Action::FastcgiWrite => self.on_fastcgi_write(res, ud),
            Action::FastcgiRead => self.on_fastcgi_read(res, ud),
            Action::ProxyRead => self.on_proxy_read(res, ud),
            Action::FileRead => self.on_file_read(res, ud),
            Action::SpliceFile => self.on_splice_file(res, ud),
            Action::SpliceSock => self.on_splice_sock(res, ud),
            Action::SpliceWait => self.on_splice_wait(res, ud),
            Action::WriteWait => self.on_write_wait(res, ud),
            Action::ProxyStreamWrite => self.on_proxy_stream_write(res, ud),
            Action::FastcgiStreamWrite => self.on_fastcgi_stream_write(res, ud),
            Action::H2Stream => self.on_h2_stream(res, ud),
        }
    }

    /// keepalive idle-deadline expiry (mirrors ngx_http_keepalive's
    /// idle timer expiry → ngx_close_connection): close only if the
    /// target conn is still in the slab and idle-waiting (ka_idle);
    /// stale deadlines (request already started / connection
    /// generation changed) are dropped by fire_deadline's validation
    /// or re-checked here.
    fn on_keepalive_timeout(&mut self, res: i32, conn_cookie: Cookie) {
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
    fn on_client_header_timeout(&mut self, res: i32, conn_cookie: Cookie) {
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

    fn on_accept(&mut self, res: i32, ud: Cookie) {
        // listener index (Task::Accept(i) — chained registration and TLS grouping criterion)
        let idx = match self.slab.get(ud) {
            Some(t) => match &*t {
                Task::Accept(i) => *i,
                _ => return,
            },
            None => return,
        };
        if res < 0 {
            // cf. the ngx_event_accept error branch. TODO: EMFILE backoff retry
            ngx_core::ngx_error!("accept failed: {}", res);
            return;
        }

        let fd = res;
        // draining/noaccept stop accepting (cf. ngx_close_listening_sockets
        // stopping accepts; committed SQEs still complete → new connections close directly)
        if self.draining || self.noaccept {
            unsafe {
                libc::close(fd);
            }
            return;
        }
        // single-shot chaining: register the next accept SQE for the same listener immediately
        self.register_accept(idx);
        // worker_connections enforcement (cf. ngx_get_connection
        // "worker_connections are not enough": over the limit after accept completes →
        // close + warn)
        if self.max_connections > 0 && self.active_connections() >= self.max_connections {
            ngx_core::ngx_warn!("worker_connections are not enough");
            unsafe {
                libc::close(fd);
            }
            return;
        }
        let peer = match peer_addr_of(fd) {
            Ok(p) => p,
            Err(_) => {
                unsafe {
                    libc::close(fd);
                }
                return;
            }
        };
        set_nodelay(fd); // cf. the nginx tcp_nodelay default on

        let mut conn = HttpConn::new(fd, peer);
        conn.listener_idx = idx; // accepting listener (default-server criterion)
                                 // idle timeout duration (the effective value of the listener's default server —
                                 // deviation: Host-routed server/location-level overrides do not participate)
        conn.ka_timeout = self
            .config
            .effective_keepalive_timeout(&self.config.servers[self.default_idx_for(&conn)], None);
        // client_header_timeout duration (same default-server
        // criterion/deviation as ka_timeout) + the window start: armed
        // at connection setup (cf. ngx_http_init_connection's
        // ngx_add_timer — covers the plaintext first-request wait and
        // the TLS handshake wait)
        conn.ch_timeout = self.config.effective_client_header_timeout(
            &self.config.servers[self.default_idx_for(&conn)],
            None,
        );
        conn.ch_deadline = Some(Instant::now() + conn.ch_timeout);
        // TLS connection (cf. ngx_ssl_init + handshake start): rustls
        // ServerConnection + TlsHandshake state
        if let Some(cfg) = self.tls_listeners[idx].clone() {
            match ServerConnection::new(cfg) {
                Ok(inner) => {
                    conn.tls = Some(TlsSession {
                        inner: Arc::new(Mutex::new(inner)),
                        in_buf: Vec::new(),
                        out_buf: Vec::new(),
                        write_off: 0,
                        expecting_write: false,
                        sni: None,
                    });
                    conn.state = ConnState::TlsHandshake;
                }
                Err(e) => {
                    ngx_core::ngx_warn!("tls init failed: {}", e);
                    unsafe {
                        libc::close(fd);
                    }
                    return;
                }
            }
        }
        let cookie = self.slab.insert(Task::Conn(conn));
        self.register_read(cookie);
    }

    /// Idle criterion for the h2 conn reaping (the sweep + the drain
    /// close; cf. the ngx_http_v2_handle_connection idle transition — no
    /// output queued, no active stream, nothing queued): the conn task
    /// sits in Reading with its armed read pending; the stream tasks are
    /// idle in the shared state. `draining` closes regardless of the
    /// keepalive window (cf. ngx_exiting finalizing through
    /// ngx_http_close_connection). Static-path conns (ka_idle set by
    /// finish_response) are excluded — the KaIdle deadline reaps those
    /// (one reaping mechanism per conn).
    fn h2_idle_for_close(c: &HttpConn, draining: bool) -> bool {
        if c.h2.is_none() || c.state != ConnState::Reading || !c.write_buf.is_empty() || c.ka_idle {
            return false;
        }
        match c.h2_shared.as_ref() {
            // pre-first-request conn (no stream ever dispatched): the drain
            // closes it (nothing in flight); the idle reaping is not armed —
            // the stall window is bounded by the client_header_timeout
            // deadline instead (fire → GOAWAY, cf. on_client_header_timeout)
            None => draining,
            Some(sh) => {
                let sh = sh.lock().unwrap_or_else(|e| e.into_inner());
                if sh.busy
                    || sh.active != 0
                    || !sh.queue.is_empty()
                    || !sh.pending_frames.is_empty()
                    || !sh.lead_frames.is_empty()
                {
                    return false;
                }
                match sh.idle_since {
                    Some(t) => draining || t.elapsed() >= c.ka_timeout,
                    // mid-transition (a stale stamp predating the spawn —
                    // unreachable under the event-loop serialization;
                    // defensive: never close on an unverified stamp)
                    None => false,
                }
            }
        }
    }

    /// Periodic h2 idle sweep (heartbeat-driven, ≈1 s cadence): closes the
    /// conns matching [`Self::h2_idle_for_close`] — shutdown-first wakes
    /// the armed read and sends FIN (cf. on_keepalive_timeout), then the
    /// removal drops the conn (the armed_reads retention keeps the read
    /// buffer alive until the CQE lands).
    fn sweep_idle_h2(&mut self) {
        let draining = self.draining;
        let cookies = self.slab.scan_cookies_if(|t| match t {
            Task::Conn(c) => Self::h2_idle_for_close(c, draining),
            _ => false,
        });
        let mut n = 0usize;
        for cookie in cookies {
            let fd = match self.slab.get(cookie) {
                Some(t) => match &*t {
                    Task::Conn(c) if c.fd >= 0 => c.fd,
                    _ => continue,
                },
                None => continue,
            };
            unsafe {
                libc::shutdown(fd, libc::SHUT_RDWR);
            }
            self.remove_task(cookie); // drop → close fd; the retention entry is reaped at the CQE
            n += 1;
        }
        if n > 0 {
            ngx_core::ngx_notice!("closed {} idle h2 connections", n);
        }
    }

    /// Close idle connections (mirrors ngx_close_idle_connections:
    /// batch cleanup on QUIT). idle = HTTP/1 connections waiting for
    /// the next request (parser back at the request-line start, no
    /// in-flight request/response/proxy) plus the idle h2 conns of
    /// [`Self::h2_idle_for_close`] (no active/queued stream, no pending
    /// output — conns with in-flight streams stay until their drain).
    fn close_idle_connections(&mut self) {
        // DNS-pending connections dropped directly (no upstream continuation while draining)
        self.dns_waiters.clear();
        let draining = self.draining;
        let n = self.slab.remove_if(|t| match t {
            Task::Conn(c) => {
                (c.state == ConnState::Reading
                    && c.h2.is_none()
                    && c.pending_request.is_none()
                    && c.body_left == 0
                    && c.proxy.is_none()
                    && c.write_buf.is_empty()
                    && c.parser.is_idle())
                    || Self::h2_idle_for_close(c, draining)
            }
            _ => false,
        });
        if n > 0 {
            ngx_core::ngx_notice!("closed {} idle connections", n);
        }
        // purge the deadline entries of the bulk-removed idle conns
        // (cf. ngx_del_timer — remove_if does not go through remove_task)
        let slab = &self.slab;
        self.deadlines.sweep_dead(|c| slab.get(c).is_some());
    }

    fn on_heartbeat(&mut self, res: i32) {
        if res < 0 && res != -libc::ETIME {
            ngx_core::ngx_error!("heartbeat error: {}", res);
        }
        // log buffer fallback flush (cf. the ngx_http_log_module periodic flush semantics)
        self.flush_log();
        // DNS result collection (cf. the ngx_resolver completion notification — heartbeat-polling simplification)
        self.drain_dns();
        // deadline scan (cf. the ngx timer-wheel expiry pass — heartbeat-driven
        // simplification; runs before the drain check so timeout-closed idle
        // conns are reflected in active_connections)
        self.check_timeouts();
        // h2 idle sweep (every 10 heartbeats ≈ 1 s): reap proxy h2 conns idle
        // beyond keepalive_timeout — or immediately while draining (cf. the
        // ngx_http_v2_handle_connection keepalive arm + ngx_exiting). Runs
        // before the drain check so swept conns are reflected in
        // active_connections.
        self.idle_sweep_phase = self.idle_sweep_phase.wrapping_add(1);
        if self.idle_sweep_phase % 10 == 0 {
            self.sweep_idle_h2();
        }
        if self.stop.load(Ordering::Relaxed) {
            self.running = false;
        } else if self.draining {
            // in-flight drain complete (cf. the ngx_exiting exit path: no active connections)
            if self.active_connections() == 0 {
                ngx_core::ngx_notice!("worker exiting (drained)");
                self.running = false;
            }
        }
        // periodic multishot: the kernel repeats automatically — no re-registration needed
    }

    fn on_signal(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let sig_task = match Arc::try_unwrap(task) {
            Ok(Task::Signal(s)) => s,
            Ok(_) | Err(_) => return,
        };

        if res == mem::size_of::<signalfd_siginfo>() as i32 {
            // SAFETY: Read completed (CQE received) — the kernel no longer writes the info buffer
            let si = unsafe { &*sig_task.info.get() };
            let signo = si.ssi_signo as libc::c_int;
            ngx_core::ngx_notice!("signal received: {}", ngx_event::signal::signal_name(signo));
            // cf. ngx_worker_process_cycle: QUIT → graceful stop (stop accepting +
            // exit the loop); TERM/INT → immediate termination (ngx_terminate); USR1 →
            // reopen logs (ngx_reopen)
            match signo {
                libc::SIGQUIT => {
                    // graceful stop (cf. the ngx_quit branch of ngx_worker_process_cycle:
                    // gracefully shutting down → stop accepting + close idle connections +
                    // exit after draining in-flight)
                    ngx_core::ngx_notice!("gracefully shutting down");
                    self.draining = true;
                    self.close_idle_connections();
                }
                libc::SIGTERM | libc::SIGINT => {
                    self.flush_log();
                    std::process::exit(0);
                }
                libc::SIGUSR1 => self.reopen_logs(),
                libc::SIGWINCH => {
                    // noaccept (cf. the ngx_noaccept branch of ngx_worker_process_cycle:
                    // ngx_noaccept branch: ngx_noaccepting = 1 +
                    // ngx_close_listening_sockets — stop accepting,
                    // in-flight connections are served normally)
                    ngx_core::ngx_notice!("noaccept");
                    self.noaccept = true;
                }
                _ => {}
            }
            // read loop: reinsert and register the next Read (old cookie generation +1 invalidated)
            let nc = self.slab.insert(Task::Signal(sig_task));
            self.register_signal(nc);
        } else if res < 0 {
            ngx_core::ngx_error!("signalfd read error: {}", res);
            // error path: no re-registration (the server keeps running/stopping via heartbeat)
        }
        // other res (partial read, unreachable under signalfd semantics): task dropped
    }

    /// TLS handshake CQE (mirrors the ngx_ssl_handshake state
    /// machine; read/write SQEs share user_data — disambiguated by
    /// expecting_write).
    fn on_tls_handshake(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        // a real CQE means the kernel finished writing the armed read
        // buffer — release the retention entry (a handshake write CQE
        // finds no entry; the removal is a no-op there)
        self.armed_reads.remove(&cookie);
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.tls.take().expect("tls 会话");
        if res < 0 {
            ngx_core::ngx_warn!("tls handshake io error: {}", res);
            return; // sess/conn drop → close fd
        }
        if res == 0 {
            // peer close (during handshake): cf. ngx_closed_connection
            return;
        }
        if sess.expecting_write {
            // write CQE: consume the sent portion
            sess.write_off += res as usize;
            if sess.write_off >= sess.out_buf.len() {
                sess.out_buf.clear();
                sess.write_off = 0;
            }
        } else {
            // read CQE: client ciphertext into rustls
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes read_buf
            let data: &[u8] = unsafe { std::slice::from_raw_parts(conn.read_buf.as_ptr(), n) };
            sess.in_buf.extend_from_slice(data);
            // SNI parsing (cf. the ngx_ssl_get_server_name input source — first-read
            // attempt; ClientHello fragmented and incomplete → retry on the next read)
            if sess.sni.is_none() {
                sess.sni = parse_client_hello_sni(&sess.in_buf);
            }
        }
        let done = match sess.pump() {
            Ok(d) => d,
            Err(e) => {
                ngx_core::ngx_warn!("tls handshake error: {}", e);
                return; // drop → close fd
            }
        };
        if !sess.out_buf.is_empty() {
            // handshake output not fully sent (ServerHello/Cert/Finished/ticket)
            sess.expecting_write = true;
            conn.tls = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_tls_write(nc);
            return;
        }
        sess.expecting_write = false;
        // SNI server preference (cf. ngx_http_ssl_servername — the SNI-hit
        // server becomes the connection's default virtual host (Host-miss requests
        // fall back to it); matching order same as server_name routing: exact >
        // wildcard (longest suffix/prefix first) > regex; scoped to the
        // accepting listener's server group (cf. the addr_conf virtual_names
        // search). Read before sess moves in)
        if done {
            if let Some(name) = sess.sni.as_deref().filter(|n| !n.is_empty()) {
                let ln = name.to_lowercase();
                let group = self.listener_group(conn.listener_idx);
                let mut idx = config::match_wildcard_names(
                    group
                        .iter()
                        .map(|&i| &self.config.servers[i].server_name[..]),
                    &ln,
                )
                .map(|rel| group[rel]);
                if idx.is_none() {
                    // regex server_name (declaration order — cf. the flattening approximation)
                    for &i in group {
                        let hit = self.config.servers[i].server_name.iter().any(|n| {
                            n.strip_prefix('~')
                                .and_then(crate::config::server_name_regex)
                                .map(|re| re.is_match(&ln))
                                .unwrap_or(false)
                        });
                        if hit {
                            idx = Some(i);
                            break;
                        }
                    }
                }
                conn.sni_server = idx;
            }
        }
        conn.tls = Some(sess);
        if done {
            // handshake complete → plaintext pipeline (Reading state with tls: read decrypts/write encrypts).
            // cf. the client Finished arriving in the same packet as the first request: rustls has
            // decrypted and cached the plaintext — drain it into the pipeline immediately (otherwise the
            // request stalls until the next read; the client idles into deadlock)
            conn.state = ConnState::Reading;
            // the client_header window restarts for the post-handshake
            // request wait (cf. ngx_http_wait_request_handler's
            // ngx_add_timer after the handshake completes — the
            // handshake stall itself was covered by the accept-time
            // window)
            conn.ch_deadline = Some(Instant::now() + conn.ch_timeout);
            // ALPN h2 → h2 mode (cf. the ngx_http_v2 post-handshake initialization)
            let alpn_h2 = conn
                .tls
                .as_ref()
                .and_then(|t| {
                    let rs = t.inner.lock().unwrap_or_else(|e| e.into_inner());
                    rs.alpn_protocol().map(|a| a == b"h2")
                })
                .unwrap_or(false);
            if alpn_h2 {
                conn.h2 = Some(H2Conn::new());
                conn.h2_checked = true;
            }
            let mut plain = Vec::new();
            if let Some(tls) = conn.tls.as_mut() {
                let _ = tls.read_plain(&mut plain);
            }
            if !plain.is_empty() {
                if conn.h2.is_some() {
                    self.feed_h2_tls(conn, &plain);
                } else {
                    self.feed_read_data(conn, &plain);
                }
                return;
            }
        }
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_read(nc);
    }

    fn on_read(&mut self, res: i32, cookie: Cookie) {
        // take-out-modify-reinsert: the old cookie's generation is +1, invalidating it
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        // a real CQE means the kernel finished writing the armed read
        // buffer — release the retention entry (cf. on_proxy_read)
        self.armed_reads.remove(&cookie);
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };

        if res > 0 {
            // request activity → idle wait ends (cf. ngx_http_keepalive: the
            // idle deadline was purged with the old cookie by remove_task
            // above; the ka_idle flag guards any in-flight expiry)
            conn.ka_idle = false;
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes read_buf; n <= READ_BUF_CAP
            let raw: &[u8] = unsafe { std::slice::from_raw_parts(conn.read_buf.as_ptr(), n) };
            // TLS: ciphertext decrypted to plaintext (cf. the ngx_ssl_read read path; connections
            // whose handshake completed dispatch plaintext into the parse pipeline here)
            let mut plain: Vec<u8>;
            let data: &[u8] = if let Some(tls) = conn.tls.as_mut() {
                tls.in_buf.extend_from_slice(raw);
                if let Err(e) = tls.pump() {
                    ngx_core::ngx_warn!("tls read error: {}", e);
                    return; // drop conn → close fd
                }
                plain = Vec::new();
                if let Err(e) = tls.read_plain(&mut plain) {
                    ngx_core::ngx_warn!("tls plaintext extract failed: {}", e);
                    return;
                }
                &plain
            } else {
                raw
            };

            // h2c prior-knowledge detection (cf. the ngx_http_v2 preface
            // check; first-chunk decision on a plaintext connection)
            if conn.tls.is_none() && conn.h2.is_none() {
                if !conn.h2_checked {
                    conn.h2_checked = true;
                    if data.len() >= PREFACE.len() {
                        if data.starts_with(PREFACE) {
                            conn.h2 = Some(H2Conn::new());
                            let rest = data[PREFACE.len()..].to_vec();
                            self.feed_h2(conn, &rest);
                            return;
                        }
                    } else if PREFACE.starts_with(data) {
                        // possibly a preface prefix: pending, wait for more bytes
                        conn.h2_pre = data.to_vec();
                        let nc = self.slab.insert(Task::Conn(conn));
                        self.register_read(nc);
                        return;
                    }
                }
                if !conn.h2_pre.is_empty() {
                    let mut buf = mem::take(&mut conn.h2_pre);
                    buf.extend_from_slice(data);
                    if buf.len() >= PREFACE.len() {
                        if buf.starts_with(PREFACE) {
                            conn.h2 = Some(H2Conn::new());
                            let rest = buf[PREFACE.len()..].to_vec();
                            self.feed_h2(conn, &rest);
                            return;
                        }
                        // HTTP/1 request: the accumulated buffer is complete data
                        self.feed_read_data(conn, &buf);
                        return;
                    }
                    // still insufficient: keep waiting
                    conn.h2_pre = buf;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_read(nc);
                    return;
                }
            }
            if conn.h2.is_some() {
                if conn.tls.is_some() {
                    self.feed_h2_tls(conn, data);
                } else {
                    self.feed_h2(conn, data);
                }
                return;
            }
            self.feed_read_data(conn, data);
        } else if res == 0 {
            // peer close (FIN): cf. ngx_event_closed; conn drop closes the fd
        } else {
            ngx_core::ngx_warn!("connection read error: {}", res);
        }
        // conn destroyed on error/drop paths; the normal path already moved it into the slab
    }

    /// Read-data dispatch after plaintext/ciphertext decryption
    /// (body phase / parse pipeline / proxy routing — mirrors
    /// ngx_http_request_handler's read-event handling). TLS and
    /// plaintext share it (mirrors ngx_ssl_read feeding the same
    /// pipeline after decryption).
    fn feed_read_data(&mut self, mut conn: HttpConn, data: &[u8]) {
        // body phase (cf. ngx_http_discard_request_body: after headers complete,
        // before the response is sent, read the body to exhaustion; discard semantics: count without storing).
        // All bytes read in this phase belong to the body (pipelining: bytes beyond CL
        // and bytes beyond the chunked terminating chunk are kept in pipeline_buf for re-feeding
        // — cf. the keepalive handler).
        if conn.in_body_phase() {
            // chunked body (cf. the ngx_http_request_body chunked state machine
            // — fully buffered: accumulate raw bytes, complete decoding)
            if conn.chunked_body {
                conn.body_buf.extend_from_slice(data);
                match self.advance_chunked(&mut conn) {
                    ChunkedOutcome::Continue => {
                        let nc = self.slab.insert(Task::Conn(conn));
                        self.register_read(nc);
                    }
                    ChunkedOutcome::Complete => self.body_complete(conn),
                    ChunkedOutcome::TooLarge => self.chunked_body_error(conn, 413),
                    ChunkedOutcome::Malformed => self.chunked_body_error(conn, 400),
                }
                return;
            }
            // proxy: store-and-forward body (cf. the proxy body forwarding source);
            // static keeps discard semantics.
            let before = conn.body_left;
            if conn.proxy_body_store {
                let take = (data.len() as u64).min(before) as usize;
                conn.body_buf.extend_from_slice(&data[..take]);
            }
            conn.body_left = before.saturating_sub(data.len() as u64);
            if conn.body_left == 0 && before < data.len() as u64 {
                // pipelining: bytes beyond CL = the next request (kept for re-feeding after
                // the response — cf. ngx_http_keepalive_handler)
                conn.pipeline_buf
                    .extend_from_slice(&data[before as usize..]);
            }
            if conn.body_left == 0 {
                self.body_complete(conn);
            } else {
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
            }
            return;
        }

        let (feed, consumed) = conn.parser.feed_progress(data);
        // client_header window lifecycle (cf. ngx_http_process_request's
        // ngx_del_timer): the wait window ends when the request completes
        // or fails to parse; a subsequent request cycle re-arms fresh at
        // its first partial read
        if !matches!(feed, RequestFeed::NeedMore) {
            conn.ch_deadline = None;
        }
        match feed {
            RequestFeed::NeedMore => {
                // fresh window for a subsequent request cycle (the
                // pre-first-request window was armed at accept /
                // handshake completion)
                if conn.ch_deadline.is_none() {
                    conn.ch_deadline = Some(Instant::now() + conn.ch_timeout);
                }
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
            }
            RequestFeed::Done(req) => {
                // URI normalization (cf. process_request_uri: the request-line phase)
                let normalized = match normalize(&req.line.uri, req.line.uri_flags) {
                    Ok(n) => n,
                    Err(_) => {
                        // %00 / .. out of bounds → 400 (http-level error_page,
                        // location unknown)
                        let mut resp = error_page(req.line.version, 400, false);
                        if !self.config.error_pages.is_empty() {
                            let server = &self.config.servers[0];
                            let orig = String::from_utf8_lossy(&req.line.uri).into_owned();
                            resp = self.apply_error_page(
                                &self.config.error_pages,
                                resp,
                                req.line.version,
                                server,
                                Some(&orig),
                            );
                        }
                        self.apply_response(conn, &resp, false, None);
                        return;
                    }
                };
                // zero-copy UTF-8 views (valid input borrows the parsed
                // bytes; the lossy fallback only fires on malformed input)
                let path = utf8_view(&normalized);
                let path_str = path.as_ref();
                let host = req.header("host").map(utf8_view);
                let server = self.config.find_server_in_group(
                    self.listener_group(conn.listener_idx),
                    host.as_deref(),
                    self.default_idx_for(&conn),
                );
                let loc = self.config.find_location(server, path_str);

                // semantic validation (header processing + handler method)
                if let Err(mut resp) = self.validate_request(&req, server, loc) {
                    let err_pages = self.config.effective_error_pages(server, loc);
                    if !err_pages.is_empty() {
                        resp = self.apply_error_page(
                            err_pages,
                            resp,
                            req.line.version,
                            server,
                            Some(path_str),
                        );
                    }
                    // LOG phase (cf. finalize: validation failures are also logged)
                    let log_line = self.run_log_phase(&conn, &req, &resp);
                    self.apply_response(conn, &resp, false, log_line);
                    return;
                }

                // ==== phase engine (cf. ngx_http_core_phase_engine:
                // PREACCESS → ACCESS → CONTENT resolution during header completion — the proxy decision
                // affects the body reception mode (store-forward vs discard), cf.
                // the ngx_http_proxy_handler dispatch timing) ====
                // keepalive_timeout 0 → disable keepalive (cf. the nginx keepalive
                // handler: r->keepalive set to 0 → the header filter sends
                // Connection: close, no connection reuse; h2 multiplexing not applicable)
                let keep_alive = decide_keep_alive(&req)
                    && self.config.effective_keepalive_timeout(server, loc)
                        > std::time::Duration::ZERO;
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
                // resolution products stored on conn (consumed when the body is read to exhaustion — cf. ngx_http_request_t
                // carrying the content-handler decision timing)
                match outcome {
                    PhaseOutcome::Proxy(plan) => conn.pending_plan = Some(plan),
                    PhaseOutcome::Fastcgi(plan) => conn.pending_fastcgi = Some(plan),
                    PhaseOutcome::Response(resp) => conn.pending_resp = Some(resp),
                    PhaseOutcome::Next => {
                        // no content module hit (e.g. the registry after static was removed) →
                        // 404 (cf. the phase-engine no-handler semantics)
                        conn.pending_resp = Some(error_page(req.line.version, 404, keep_alive));
                    }
                }
                // upstream store-and-forward gate (proxy: buffered
                // forwarding; fastcgi: the body feeds the STDIN stream)
                let is_proxy = conn.pending_plan.is_some() || conn.pending_fastcgi.is_some();

                // body phase entry (cf. the discard timing after CL validation passes):
                // the remaining bytes of this chunk (after the consumed offset) are the body start
                if let Some(cl) = content_length_of(&req) {
                    if cl > 0 {
                        let start = consumed.min(data.len());
                        let rest = (data.len() - start) as u64;
                        // pipelining: bytes beyond CL = the next request (kept for
                        // re-feeding — cf. ngx_http_keepalive_handler)
                        if rest > cl {
                            conn.pipeline_buf
                                .extend_from_slice(&data[start + cl as usize..]);
                        }
                        // proxy: store-and-forward; static: discard (semantics)
                        conn.proxy_body_store = is_proxy;
                        if conn.proxy_body_store {
                            let take = (rest as usize).min(cl as usize);
                            conn.body_buf.extend_from_slice(&data[start..start + take]);
                        }
                        conn.body_left = cl.saturating_sub(rest);
                        conn.pending_request = Some(req);
                        if conn.body_left == 0 {
                            self.body_complete(conn);
                        } else {
                            let nc = self.slab.insert(Task::Conn(conn));
                            self.register_read(nc);
                        }
                        return;
                    }
                }
                // chunked body phase (cf. the ngx_http_read_client_request_body
                // chunked branch; fully buffered: raw-byte accumulation, complete decoding)
                let chunked_body = req
                    .header("transfer-encoding")
                    .map(|v| String::from_utf8_lossy(v).to_lowercase().trim() == "chunked")
                    .unwrap_or(false);
                if chunked_body {
                    conn.chunked_body = true;
                    conn.proxy_body_store = is_proxy;
                    conn.body_limit = server
                        .effective_client_max_body_size(loc, self.config.client_max_body_size);
                    let start = consumed.min(data.len());
                    conn.body_buf.extend_from_slice(&data[start..]);
                    conn.pending_request = Some(req);
                    match self.advance_chunked(&mut conn) {
                        ChunkedOutcome::Continue => {
                            let nc = self.slab.insert(Task::Conn(conn));
                            self.register_read(nc);
                        }
                        ChunkedOutcome::Complete => self.body_complete(conn),
                        ChunkedOutcome::TooLarge => self.chunked_body_error(conn, 413),
                        ChunkedOutcome::Malformed => self.chunked_body_error(conn, 400),
                    }
                    return;
                }
                // pipelining (cf. the nginx same-section batch semantics): the trailing bytes
                // after request 1's headers = request 2's start — kept for re-feeding at the keepalive transition
                if data.len() > consumed {
                    conn.pipeline_buf.extend_from_slice(&data[consumed..]);
                }
                conn.pending_request = Some(req);
                self.body_complete(conn);
            }
            RequestFeed::Err(e) => {
                ngx_core::ngx_warn!("request parse error: {:?}", e);
                let mut resp = self.parse_error_response(&e);
                // error_page: location unknown on parse failure → only http-level
                // configuration applies, server takes the default (simplification, cf. the nginx
                // approximation of parse errors going to the default server's main location)
                if !self.config.error_pages.is_empty() {
                    let server = &self.config.servers[0];
                    resp = self.apply_error_page(
                        &self.config.error_pages,
                        resp,
                        HttpVersion::HTTP_1_1,
                        server,
                        None, // parse failure: original URI unknown → @name falls back to the built-in page
                    );
                }
                self.apply_response(conn, &resp, false, None);
            }
        }
    }

    // ---- HTTP/2 (cf. a subset of src/http/v2/ngx_http_v2.c) ----

    /// h2 frame data dispatch: feed → event handling → response
    /// frame construction → write-out.
    ///
    /// TLS h2 read dispatch: after ALPN negotiates h2 the preface
    /// must still be validated — and it may span TLS records;
    /// accumulate to 24 bytes, compare, strip, then feed (mirrors
    /// the plaintext h2c detection path; once preface_seen is set,
    /// subsequent reads go straight into feed_h2). Mismatch → close
    /// the connection.
    fn feed_h2_tls(&mut self, mut conn: HttpConn, data: &[u8]) {
        let preface_done = conn.h2.as_ref().map(|h| h.preface_seen()).unwrap_or(false);
        if preface_done {
            self.feed_h2(conn, data);
            return;
        }
        let mut buf = mem::take(&mut conn.h2_pre);
        buf.extend_from_slice(data);
        match conn.h2.as_mut().expect("h2 状态机").consume_preface(&buf) {
            Ok(true) => {
                let rest = buf[PREFACE.len()..].to_vec();
                self.feed_h2(conn, &rest);
            }
            Ok(false) => {
                if PREFACE.starts_with(&buf) {
                    // fewer than 24 bytes and still a prefix: wait for more bytes
                    conn.h2_pre = buf;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_read(nc);
                } else {
                    ngx_core::ngx_warn!("tls h2: invalid preface");
                    // drop conn → close fd
                }
            }
            Err(_) => {
                ngx_core::ngx_warn!("tls h2: invalid preface");
                // drop conn → close fd
            }
        }
    }

    /// h2 request-serving outcome: a full response (the conn task
    /// writes frames) or a proxy plan (a stream task takes over — a
    /// dedicated slab stream task carries the upstream state
    /// machine). Semantics: multiple streams on one connection are
    /// processed serially (completed in order within a feed batch);
    /// GOAWAY/protocol error → frames flushed, then the connection
    /// closes.
    fn feed_h2(&mut self, mut conn: HttpConn, data: &[u8]) {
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
    fn serve_h2_request(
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
    fn write_h2_frames(&mut self, mut conn: HttpConn, frames: Vec<u8>, keep: bool) {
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

    fn on_write(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };

        if res >= 0 {
            conn.write_off += res as usize;
            if conn.write_off >= conn.write_buf.len() {
                self.write_complete(conn);
            } else {
                // partial write: resubmit the remainder (cf. the ngx_writev_chain loop)
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_write(nc);
            }
        } else if res == -libc::EAGAIN {
            // socket buffer full → POLLOUT wait, then retry the write
            // (cf. ngx_retry_write / EPOLLOUT — a transient EAGAIN is
            // never a delivery failure)
            let fd = conn.fd;
            conn.write_wait_from = Some(ConnState::Writing);
            conn.state = ConnState::WriteWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_pollout(nc, fd);
        } else {
            ngx_core::ngx_warn!("connection write error: {}", res);
        }
    }

    /// TLS handshake-phase output send SQE (out_buf[write_off..];
    /// mirrors the handshake write layer).
    fn register_tls_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => match c.tls.as_ref() {
                Some(t) => {
                    let buf = &t.out_buf[t.write_off..];
                    (c.fd, buf.as_ptr(), buf.len())
                }
                None => return,
            },
            _ => return,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the out_buf heap address is stable; no modification while TlsHandshake is in flight
        // (state-machine guarantee).
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// Pop an idle upstream connection from the pool (mirrors the
    /// keepalive module's pool fetch).
    fn pop_idle_conn(&mut self, host: &str, port: u16) -> Option<RawFd> {
        self.upstream_pool
            .get_mut(&(host.to_string(), port))
            .and_then(|v| v.pop())
    }

    /// Pool capacity check (mirrors the keepalive queue limit).
    fn pool_has_room(&self, cap: usize, host: &str, port: u16) -> bool {
        self.upstream_pool
            .get(&(host.to_string(), port))
            .map(|v| v.len() < cap)
            .unwrap_or(true)
    }

    /// Pop an idle FastCGI responder connection from the pool (mirrors
    /// the keepalive module's pool fetch — keyed by target identifier).
    fn pop_fastcgi_conn(&mut self, key: &str) -> Option<RawFd> {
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
    fn pop_live_fastcgi_conn(&mut self, key: &str) -> Option<RawFd> {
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
    fn fastcgi_conn_alive(fd: RawFd) -> bool {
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
    fn fastcgi_pool_has_room(&self, cap: usize, key: &str) -> bool {
        self.fastcgi_pool
            .get(key)
            .map(|v| v.len() < cap)
            .unwrap_or(true)
    }

    // ---- chunked request body (cf. the ngx_http_request_body chunked branch) ----

    /// chunked body advance: accumulation over-limit check +
    /// full-buffer decoding (on completion body_buf is replaced by
    /// the decoded bytes — mirrors proxy_request_buffering's default
    /// -on decode-and-forward semantics).
    fn advance_chunked(&self, conn: &mut HttpConn) -> ChunkedOutcome {
        // decoded-total accounting (cf. the ngx_http_request_body
        // per-chunk limit check: client_max_body_size applies to the
        // DECODED body — chunk-framing overhead must not count toward
        // the limit, so a body exactly filling it is accepted exactly
        // as the Content-Length path accepts it)
        if decoded_upto(&conn.body_buf) > conn.body_limit {
            return ChunkedOutcome::TooLarge;
        }
        // raw-buffer safety bound (fully-buffered accumulation
        // deviation): worst-case framing overhead is 6 raw bytes per
        // decoded byte (1-byte chunks: "1\r\n" + data + "\r\n"); an
        // incomplete trailing chunk growing past that bound is a
        // stall/abuse pattern → reject (the decoded check above keeps
        // legitimate bodies within the bound)
        if conn.body_buf.len() as u64 > conn.body_limit.saturating_mul(6) + 64 {
            return ChunkedOutcome::TooLarge;
        }
        match decode_chunked(&conn.body_buf) {
            Ok((decoded, consumed)) => {
                // pipelining: bytes beyond the terminating chunk = the next request (kept
                // in pipeline_buf for re-feeding after the response — cf.
                // ngx_http_keepalive_handler; deviation fixed)
                if consumed < conn.body_buf.len() {
                    conn.pipeline_buf
                        .extend_from_slice(&conn.body_buf[consumed..]);
                }
                conn.body_buf = decoded;
                ChunkedOutcome::Complete
            }
            Err(ChunkedError::Truncated) => ChunkedOutcome::Continue,
            Err(_) => ChunkedOutcome::Malformed,
        }
    }

    /// chunked body error response (413/400; mirrors the request
    /// body error path). Request headers are already parsed → use
    /// the selected server's error_page inheritance (mirrors
    /// ngx_http_find_virtual_server preceding the body phase).
    fn chunked_body_error(&mut self, conn: HttpConn, status: u16) {
        let version = conn
            .pending_request
            .as_ref()
            .map(|r| r.line.version)
            .unwrap_or(HttpVersion::HTTP_1_1);
        let host = conn
            .pending_request
            .as_ref()
            .and_then(|r| r.header("host"))
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let default_idx = self.default_idx_for(&conn);
        let server = self.config.find_server_in_group(
            self.listener_group(conn.listener_idx),
            host.as_deref(),
            default_idx,
        );
        let orig = conn
            .pending_request
            .as_ref()
            .map(|r| String::from_utf8_lossy(&r.line.uri).into_owned());
        let path = conn
            .pending_request
            .as_ref()
            .and_then(|r| normalize(&r.line.uri, r.line.uri_flags).ok())
            .map(|n| String::from_utf8_lossy(&n).into_owned());
        let loc = path
            .as_deref()
            .and_then(|p| self.config.find_location(server, p));
        let err_pages = self.config.effective_error_pages(server, loc);
        let mut resp = error_page(version, status, false);
        resp = self.apply_error_page(err_pages, resp, version, server, orig.as_deref());
        self.apply_response(conn, &resp, false, None);
    }

    /// Response-write completion finalize (mirrors
    /// ngx_http_log_handler + the keepalive handler): access log
    /// record → keepalive transition (request-cycle reset +
    /// pipelining re-feed) or close. Connections are not reused
    /// while draining (mirrors ngx_exiting finalizing through
    /// ngx_http_close_connection).
    fn finish_response(&mut self, mut conn: HttpConn) {
        // response fully sent → access log (cf. the ngx_http_log_handler
        // logging timing at the request finalize phase)
        if let Some(line) = conn.log_line.take() {
            self.log_line_to_buf(&line);
        }
        // write complete → keepalive decision (cf. ngx_http_keepalive_handler)
        if conn.keep_alive && !self.draining {
            conn.write_buf.clear();
            conn.write_off = 0;
            // TLS: pending outgoing messages (rare multi-record case) drained before switching to read
            if let Some(tls) = conn.tls.as_mut() {
                let wants = {
                    let rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                    rs.wants_write()
                };
                if wants {
                    tls.out_buf.clear();
                    tls.write_off = 0;
                    let ok = {
                        let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                        rs.write_tls(&mut tls.out_buf).is_ok()
                    };
                    if ok && !tls.out_buf.is_empty() {
                        conn.write_buf = std::mem::take(&mut tls.out_buf);
                        let nc = self.slab.insert(Task::Conn(conn));
                        self.register_write(nc);
                        return;
                    }
                }
            }
            conn.state = ConnState::Reading;
            // keepalive next request: reset the parse pipeline
            // (cf. ngx_http_set_keepalive: per-request-cycle rebuild —
            // the parser state resets like a fresh one while the
            // internal buffers keep their capacity across cycles)
            conn.parser.reset();
            // request-cycle residue cleanup (cf. the r rebuild: pending body/proxy
            // state must not cross requests — the proxy no-body path leaves
            // pending_request)
            conn.pending_request = None;
            conn.proxy_body_store = false;
            conn.body_buf.clear();
            conn.body_left = 0;
            conn.chunked_body = false;
            conn.body_limit = 0;
            // streaming file session wrap-up (the EOF path already closed the fd; defensive cleanup here)
            if let Some(f) = conn.file_sess.take() {
                unsafe {
                    libc::close(f.fd);
                }
            }
            // pipelining re-feed (cf. ngx_http_keepalive_handler: continue reading
            // the next request after finalize): the previous request's same-section trailing bytes
            // were already kept during parsing
            if !conn.pipeline_buf.is_empty() {
                let buf = std::mem::take(&mut conn.pipeline_buf);
                self.feed_read_data(conn, &buf);
                return;
            }
            // h2 pre-first-request conn: the HTTP/1 idle transition does
            // not apply — the client_header window (still live: no stream
            // dispatched yet) bounds the wait instead (fire → GOAWAY, cf.
            // ngx_http_v2_init's ngx_add_timer). Post-first-stream h2 conns
            // (window cleared at the stream) keep the KaIdle ride.
            if conn.h2.is_some() && conn.ch_deadline.is_some() {
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
                return;
            }
            // idle wait → deadline arm (cf. the ngx_add_timer of
            // ngx_http_keepalive: timeout closes the idle connection —
            // heartbeat-driven scan, no per-arm kernel timer SQE)
            conn.ka_idle = true;
            let ka_timeout = conn.ka_timeout;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_read(nc);
            self.arm_deadline(nc, ka_timeout, DeadlineKind::KaIdle);
        }
        // else: close (conn drop closes the fd)
    }

    /// Streamed file-read CQE (mirrors the ngx_http output filter
    /// chain's read loop): res > 0 → chunk into the write pipeline;
    /// res == 0 (EOF) → finalize; < 0 → warn and close.
    fn on_file_read(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let f = match conn.file_sess.as_mut() {
            Some(f) => f,
            None => return,
        };
        if res > 0 {
            let n = res as usize;
            // SAFETY: the Read CQE completed (kernel finished writing) — the buffer is readable.
            let chunk: &[u8] = unsafe { std::slice::from_raw_parts(f.read_buf.as_ptr(), n) };
            f.offset += n as u64;
            f.remaining -= n as u64;
            let out = match f.gzip.as_mut() {
                Some(gz) => match gz.feed(chunk) {
                    Ok(o) => o,
                    Err(e) => {
                        ngx_core::ngx_warn!("gzip feed failed: {}", e);
                        return; // conn drop: close client + file fds
                    }
                },
                None => chunk.to_vec(),
            };
            if out.is_empty() && f.remaining > 0 {
                // compression internal buffer not full → no output: read the next chunk (cf.
                // the deflate Z_OK no-output branch)
                conn.state = ConnState::FileReading;
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_file_read(nc);
                return;
            }
            conn.write_buf = out;
            self.commit_write(conn);
        } else if res == 0 {
            // EOF: close fd → (gzip: drain the trailer chunk first) response wrap-up
            if let Some(mut f) = conn.file_sess.take() {
                unsafe {
                    libc::close(f.fd);
                }
                if let Some(mut gz) = f.gzip.take() {
                    match gz.finish() {
                        Ok(trailer) if !trailer.is_empty() => {
                            // trailer (incl. the terminating chunk) fully sent → on_write →
                            // finish_response (file_sess already cleared)
                            conn.write_buf = trailer;
                            self.commit_write(conn);
                            return;
                        }
                        // empty trailer: wrap up directly (file_sess already cleared)
                        Ok(_) => {}
                        Err(e) => ngx_core::ngx_warn!("gzip finish failed: {}", e),
                    }
                }
            }
            self.finish_response(conn);
        } else {
            ngx_core::ngx_warn!("file read error: {}", res);
            // conn drop: close client fd + file fd (Drop cleanup)
        }
    }

    /// splice file → pipe CQE (mirrors ngx_output_chain's splice
    /// read stage): res > 0 → record the piped byte count → pipe →
    /// client stage; res == 0 (file exhausted) → finalize; < 0 →
    /// warn and close.
    fn on_splice_file(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let f = match conn.file_sess.as_mut() {
            Some(f) => f,
            None => return,
        };
        let Some(s) = f.splice.as_mut() else { return };
        if res > 0 {
            s.pending = res as u32;
            conn.state = ConnState::SpliceSock;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_splice_sock(nc);
        } else if res == 0 {
            // file exhausted (short file / normal tail chunk): close file fd → wrap up (pipe
            // headroom — under single-chunk serialization the pipe is already drained on intake)
            if let Some(f) = conn.file_sess.take() {
                unsafe {
                    libc::close(f.fd);
                }
            }
            self.finish_response(conn);
        } else {
            ngx_core::ngx_warn!("splice file error: {}", res);
            // conn drop: close client + file + pipe fds
        }
    }

    /// splice pipe → client CQE: res > 0 → advance the counters
    /// (exhausted → finalize); -EAGAIN → wait for POLLOUT; other
    /// negative values → warn and close.
    fn on_splice_sock(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let f = match conn.file_sess.as_mut() {
            Some(f) => f,
            None => return,
        };
        let Some(s) = f.splice.as_mut() else { return };
        if res > 0 {
            s.pending = s.pending.saturating_sub(res as u32);
            f.remaining = f.remaining.saturating_sub(res as u64);
            if f.remaining == 0 {
                // body exhausted: close file fd + session (pipe with drop) → wrap up
                if let Some(f) = conn.file_sess.take() {
                    unsafe {
                        libc::close(f.fd);
                    }
                }
                self.finish_response(conn);
                return;
            }
            // next chunk: file → pipe (pipe already drained — single-chunk serialization)
            conn.state = ConnState::SpliceFile;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_splice_file(nc);
        } else if res == -libc::EAGAIN {
            // client full buffer → POLLOUT wait (cf. the ngx_retry_write semantics)
            conn.state = ConnState::SpliceWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_splice_wait(nc);
        } else {
            ngx_core::ngx_warn!("splice sock error: {}", res);
            // conn drop: close all fds
        }
    }

    /// splice POLLOUT wait CQE: writable → retry the pipe →
    /// client stage.
    fn on_splice_wait(&mut self, res: i32, cookie: Cookie) {
        if res <= 0 {
            return; // anomaly/close → state kept (later cleanup via drop)
        }
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        conn.state = ConnState::SpliceSock;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_splice_sock(nc);
    }

    /// Write-wait (POLLOUT) CQE: the socket became writable → resume
    /// the write that hit EAGAIN in its recorded state (cf. the
    /// ngx_retry_write semantics of the nginx writer — the operation is
    /// re-registered, never dropped). `res <= 0` → the connection is
    /// gone (closed/error) — the task drop runs the cleanup paths.
    fn on_write_wait(&mut self, res: i32, cookie: Cookie) {
        if res <= 0 {
            return; // anomaly/close → state kept (later cleanup via drop)
        }
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let from = conn.write_wait_from.take().unwrap_or(ConnState::Writing);
        match from {
            ConnState::Writing
            | ConnState::ProxyStreaming
            | ConnState::ProxySending
            | ConnState::FastcgiSending
            | ConnState::FastcgiStreaming => {}
            // unexpected resume target — drop the task instead of
            // re-registering an unsound operation
            _ => return,
        }
        conn.state = from;
        let nc = self.slab.insert(Task::Conn(conn));
        if from == ConnState::ProxySending {
            self.register_proxy_write(nc);
        } else if from == ConnState::FastcgiSending {
            self.register_fastcgi_write(nc);
        } else {
            self.register_write(nc);
        }
    }

    /// splice file → pipe SQE (mirrors splice(2)'s file_in form:
    /// single-chunk serialization — non-blocking within pipe
    /// capacity).
    fn register_splice_file(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (file_fd, pipe_in, len) = match &*task {
            Task::Conn(c) => match &c.file_sess {
                Some(f) => match &f.splice {
                    Some(s) => (f.fd, s.pipe_in, SPLICE_CHUNK.min(f.remaining)),
                    None => return,
                },
                None => return,
            },
            _ => return,
        };
        drop(task);
        // off_in = -1: the fd's current position (lseek-positioned at session setup — cf.
        // the splice(2) off NULL semantics)
        let sqe = opcode::Splice::new(Fd(file_fd), -1, Fd(pipe_in), -1, len as u32)
            .build()
            .user_data(cookie);
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// splice pipe → client SQE (mirrors splice(2)'s sock_out
    /// form: the off argument is ignored; length = the piped byte
    /// count).
    fn register_splice_sock(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (pipe_out, client_fd, len) = match &*task {
            Task::Conn(c) => match &c.file_sess {
                Some(f) => match &f.splice {
                    Some(s) => (s.pipe_out, c.fd, s.pending),
                    None => return,
                },
                None => return,
            },
            _ => return,
        };
        drop(task);
        let sqe = opcode::Splice::new(Fd(pipe_out), -1, Fd(client_fd), -1, len)
            .build()
            .user_data(cookie);
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// splice writability wait (client buffer full → EAGAIN →
    /// POLLOUT edge — the io_uring form of ngx_write_chain's
    /// ngx_post_event retry semantics).
    fn register_splice_wait(&mut self, cookie: Cookie) {
        let fd = match self.slab.get(cookie) {
            Some(t) => match &*t {
                Task::Conn(c) => c.fd,
                _ => return,
            },
            None => return,
        };
        self.register_pollout(cookie, fd);
    }

    /// POLLOUT writability wait (cf. ngx_set_write_event / EPOLLOUT):
    /// the socket buffer is full — wait until the peer drains, then the
    /// CQE handler resumes the pending write.
    fn register_pollout(&mut self, cookie: Cookie, fd: RawFd) {
        let sqe = opcode::PollAdd::new(Fd(fd), libc::POLLOUT as u32)
            .build()
            .user_data(cookie);
        // SAFETY: PollAdd references the fd only (no buffer).
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// Register the file-read SQE (the io_uring form of
    /// ngx_read_file: pread semantics via the SQE offset; buffer =
    /// conn.read_buf — Box-stable address).
    fn register_file_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf, offset, cap) = match &*task {
            Task::Conn(c) => match &c.file_sess {
                // read length cap = min(buffer, remaining) — Range scenario file tail bound
                Some(f) => (
                    f.fd,
                    f.read_buf.as_ptr() as *mut u8,
                    f.offset,
                    (FILE_READ_CAP as u64).min(f.remaining),
                ),
                None => return,
            },
            _ => return,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, cap as u32)
            .offset(offset)
            .build()
            .user_data(cookie);
        // SAFETY: buf is the FileSess chunk buffer (Box heap object, alive
        // until the session ends — the conn task outlives every file read).
        unsafe {
            assert!(self.ring.push(sqe), "file read SQE push 失败");
        }
    }

    // ---- h2 upstream stream task (independent slab stream task; scoped
    // design deviation notes in docs/user-guide.md §8 + the backend
    // design record in docs/h2-fastcgi.md) ----

    /// Upstream-decision dispatch (called by feed_h2): busy → queue;
    /// otherwise create the stream task. Registration
    /// (mirrors ngx_http_v2's create_stream → upstream binding — the
    /// proxy and fastcgi backends share the one busy/active/queue
    /// discipline): busy/active/queue marks are set immediately; the
    /// stream-task spawn is deferred until after feed_h2's frame
    /// handling — the first feed's SETTINGS must enter lead_frames
    /// first (otherwise stream frames would race ahead on the wire).
    /// When Some is returned, the caller owns spawn_h2_stream.
    fn dispatch_h2(
        &self,
        conn: &mut HttpConn,
        q: H2Queued,
    ) -> Option<(Arc<Mutex<H2Shared>>, H2Queued)> {
        let shared = conn
            .h2_shared
            .get_or_insert_with(|| Arc::new(Mutex::new(H2Shared::new())))
            .clone();
        // Stream-window truth entry (the relay decrements the shared
        // mirror only; the conn task absorbs the consumption into this
        // entry — cf. the lazy entry creation of response_frames for
        // the static path). Queued streams get their entry at queue
        // time so the stream-level WINDOW_UPDATE deltas land while
        // they wait.
        if let Some(h2) = conn.h2.as_mut() {
            h2.ensure_stream_window(q.stream_id);
        }
        {
            let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.client_fd = conn.fd;
            // the peer address is constant per connection — set once
            // (the conn-side formatted string is reused, no per-request copy)
            if sh.remote_addr.is_empty() {
                sh.remote_addr = conn.peer_str.clone();
            }
            // the listener/SNI default-server preference — refreshed per
            // dispatch (SNI is fixed by the handshake, before any request;
            // the stream tasks read it for the synthesized-error error_page
            // lookup, cf. remote_addr above); the listener index rides along
            // so the stream tasks scope the :authority matching to this
            // listener's server group (cf. the per-addr_conf virtual_names)
            sh.server_idx = self.default_idx_for(conn);
            sh.listener_idx = conn.listener_idx;
            // TLS sharing (cf. the ngx_http_v2 ssl session passed along with c —
            // response frames encrypted when the stream task writes on behalf)
            if let Some(t) = conn.tls.as_ref() {
                sh.tls = Some(t.inner.clone());
            }
            if sh.busy {
                // single-active-stream constraint (deviation note): queued serialization
                sh.queue.push_back(q);
                return None;
            }
            sh.busy = true;
            sh.active = q.stream_id;
            // fresh activity ends any idle window (cf. the timer deletion of
            // ngx_http_v2_create_stream)
            sh.idle_since = None;
        }
        Some((shared, q))
    }

    /// Stream-task creation (mirrors ngx_http_v2's create_stream →
    /// upstream init): resolve/socket (failure → a preset error-frame
    /// task) → Connect SQE. The backend dispatches the upstream
    /// assembly (proxy: DNS + peer selection; fastcgi: the
    /// config-validated target — cf. docs/h2-fastcgi.md D1).
    fn spawn_h2_stream(&mut self, shared: Arc<Mutex<H2Shared>>, q: H2Queued) {
        let H2Queued {
            stream_id,
            req,
            body,
            backend,
            priority: _, // scheduling already consumed in take_next_queued
        } = q;
        if let H2Backend::Fastcgi(plan) = backend {
            self.spawn_h2_fastcgi_stream(shared, stream_id, req, plan, body);
            return;
        }
        let H2Backend::Proxy {
            pass,
            upstream_uri,
            timeouts,
            retry,
        } = backend
        else {
            unreachable!("backend 已分支")
        };
        // target resolution (cf. the upstream init peer selection)
        let (target_host, target_port): (String, u16) = match self.config.find_upstream(&pass.host)
        {
            Some(idx) => {
                let i = self.rr_pick(idx);
                let srv = &self.config.upstreams[idx].servers[i];
                (srv.host.clone(), srv.port)
            }
            None => (pass.host.clone(), pass.port),
        };
        // async DNS (cf. ngx_resolver — cache hit connects directly; miss →
        // DnsJob suspend + heartbeat-polled continuation; deviation note: latency ≤ heartbeat period)
        if target_host.parse::<std::net::IpAddr>().is_err() {
            if let Some((sa, _naddrs)) = self.dns_cache.pick(&target_host) {
                // address-level failover candidates (cf. the round_robin naddrs budget —
                // multi-address = multi-peer)
                let candidates = self
                    .dns_cache
                    .all_fresh(&target_host)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| *a != sa)
                    .collect();
                self.spawn_h2_stream_connect(
                    shared,
                    stream_id,
                    req,
                    timeouts,
                    upstream_uri,
                    body,
                    pass.host.clone(),
                    pass.port,
                    target_host,
                    target_port,
                    sa,
                    candidates,
                    retry,
                );
                return;
            }
            let id = self.dns_seq;
            self.dns_seq = self.dns_seq.wrapping_add(1);
            if self
                .dns_tx
                .send(DnsJob {
                    id,
                    host: target_host.clone(),
                    port: target_port,
                })
                .is_err()
            {
                ngx_core::ngx_warn!("dns resolver thread unavailable");
                self.spawn_h2_stream_ready(
                    shared,
                    stream_id,
                    req,
                    H2Up::Proxy(ProxySession::dummy()),
                    true,
                    502,
                    H2Op::ClientWrite,
                    Self::h2_error_frames(stream_id, 502),
                    Vec::new(),
                    config::NextUpstreamPolicy::default(),
                );
                return;
            }
            self.h2_dns_waiters.insert(
                id,
                H2DnsWait {
                    shared,
                    stream_id,
                    req,
                    timeouts,
                    upstream_uri,
                    body,
                    retry,
                    pass_host: pass.host.clone(),
                    pass_port: pass.port,
                    target_host,
                    target_port,
                },
            );
            return;
        }
        let sa = match target_host.parse::<std::net::IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, target_port),
            Err(_) => return, // is_err already checked above — unreachable
        };
        self.spawn_h2_stream_connect(
            shared,
            stream_id,
            req,
            timeouts,
            upstream_uri,
            body,
            pass.host.clone(),
            pass.port,
            target_host,
            target_port,
            sa,
            Vec::new(),
            retry,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_h2_stream_connect(
        &mut self,
        shared: Arc<Mutex<H2Shared>>,
        stream_id: u32,
        req: ParsedRequest,
        timeouts: ProxyTimeouts,
        upstream_uri: Vec<u8>,
        body: Vec<u8>,
        pass_host: String,
        pass_port: u16,
        target_host: String,
        target_port: u16,
        target: SocketAddr,
        candidates: Vec<SocketAddr>,
        retry: config::NextUpstreamPolicy,
    ) {
        // $proxy_host (named upstream → group name; literal → host[:port])
        let host_header = if self.config.find_upstream(&pass_host).is_some() {
            pass_host.clone()
        } else {
            proxy::proxy_host_header(&pass_host, pass_port)
        };
        // upstream keepalive pool (cf. the ngx_http_upstream_keepalive_module
        // — only groups configured with keepalive enter the pool; literal hosts have no pool)
        let pool_key: Option<(String, u16, usize)> = match self.config.find_upstream(&pass_host) {
            Some(idx) => {
                let u = &self.config.upstreams[idx];
                if u.keepalive > 0 {
                    Some((target_host.clone(), target_port, u.keepalive))
                } else {
                    None
                }
            }
            None => None,
        };
        // idle connection reuse (cf. the keepalive pool-fetch path)
        let idle = match &pool_key {
            Some((h, p, _)) => self.pop_idle_conn(h, *p),
            None => None,
        };
        let req_buf = proxy::build_proxy_request(
            req.line.method,
            &upstream_uri,
            req.line.args.as_deref(),
            &req.headers,
            &host_header,
            &body,
            pool_key.is_some(),
        );
        // socket/addr failure → preset 502-frame task (DNS already resolved by the caller)
        let (op, out_pending, backend, dead, dead_status) =
            match to_sockaddr(target).map(|(d, sa, l)| (target, d, sa, l)) {
                Ok((_t, domain, sa, sa_len)) => {
                    // reuse pool connection: skip socket/connect (cf. the upstream init
                    // reuse branch — directly Sending)
                    if let Some(fd) = idle {
                        let method = req.line.method;
                        return self.spawn_h2_stream_ready(
                            shared,
                            stream_id,
                            req,
                            H2Up::Proxy(Box::new(ProxySession {
                                sockaddr: sa,
                                sa_len,
                                fd,
                                phase: ProxyPhase::Sending,
                                read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
                                req_buf,
                                req_off: 0,
                                resp_buf: Vec::new(),
                                hdr_parser: HeadersParser::default(),
                                sl_parser: StatusLineParser::new(),
                                sl_fed: 0,
                                status: None,
                                status_consumed: 0,
                                headers: Vec::new(),
                                hdr_done: false,
                                hdr_end: 0,
                                body_expect: None,
                                method,
                                pool_key: pool_key.clone(),
                                timeouts,
                                stream: None,
                                meta: PeerMeta {
                                    upstream_idx: None,
                                    peer_tries: 1,
                                    attempts: 1,
                                    target: (target_host.clone(), target_port),
                                    retry: Default::default(),
                                    server_idx: None,
                                    retry_start: None,
                                    hash_key: None,
                                    remote_ip: None,
                                },
                                reused: true,
                            })),
                            false,
                            0,
                            H2Op::UpstreamWrite,
                            Vec::new(),
                            candidates,
                            retry,
                        );
                    }
                    // make_upstream_socket: socket/fcntl failure unified as -1
                    // (fd already closed internally) — blocking fds never enter the io_uring path
                    let fd = make_upstream_socket(domain);
                    if fd < 0 {
                        ngx_core::ngx_warn!("h2 proxy socket failed");
                        (
                            H2Op::ClientWrite,
                            Self::h2_error_frames(stream_id, 502),
                            H2Up::Proxy(ProxySession::dummy()),
                            true,
                            502u16,
                        )
                    } else {
                        (
                            H2Op::Connect,
                            Vec::new(),
                            H2Up::Proxy(Box::new(ProxySession {
                                sockaddr: sa,
                                sa_len,
                                fd,
                                phase: ProxyPhase::Connecting,
                                read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
                                req_buf,
                                req_off: 0,
                                resp_buf: Vec::new(),
                                hdr_parser: HeadersParser::default(),
                                sl_parser: StatusLineParser::new(),
                                sl_fed: 0,
                                status: None,
                                status_consumed: 0,
                                headers: Vec::new(),
                                hdr_done: false,
                                hdr_end: 0,
                                body_expect: None,
                                method: req.line.method,
                                pool_key: pool_key.clone(),
                                timeouts,
                                stream: None,
                                meta: PeerMeta {
                                    upstream_idx: None,
                                    peer_tries: 1,
                                    attempts: 1,
                                    target: (target_host.clone(), target_port),
                                    retry: Default::default(),
                                    server_idx: None,
                                    retry_start: None,
                                    hash_key: None,
                                    remote_ip: None,
                                },
                                reused: false,
                            })),
                            false,
                            0,
                        )
                    }
                }
                Err(_) => (
                    H2Op::ClientWrite,
                    Self::h2_error_frames(stream_id, 502),
                    H2Up::Proxy(ProxySession::dummy()),
                    true,
                    502,
                ),
            };
        self.spawn_h2_stream_ready(
            shared,
            stream_id,
            req,
            backend,
            dead,
            dead_status,
            op,
            out_pending,
            candidates,
            retry,
        );
    }

    /// FastCGI stream-task assembly (mirrors the HTTP/1 `start_fastcgi`'s
    /// opening assembly inside the h2 stream-task skeleton — cf.
    /// docs/h2-fastcgi.md D1/D6): the target is config-validated (IP
    /// literal or unix socket — no DNS path, no retry); the h2-buffered
    /// request body feeds the STDIN stream; with `fastcgi_keep_conn` an
    /// idle pooled connection is reused past the connect phase (the
    /// MSG_PEEK liveness probe drops a stale one). Failures preset the
    /// error-frame task (target parse / sockaddr / socket → 502; an
    /// oversized parameter list → 500, cf. the vendor's request-record
    /// ALERT).
    fn spawn_h2_fastcgi_stream(
        &mut self,
        shared: Arc<Mutex<H2Shared>>,
        stream_id: u32,
        req: ParsedRequest,
        plan: FastcgiPlan,
        body: Vec<u8>,
    ) {
        // phase timeouts ride in the plan (the fastcgi_*_timeout
        // directives — unset phases keep the 60s default)
        let timeouts = plan.timeouts;
        // keep_conn (fastcgi_keep_conn) — sets the FCGI_KEEP_CONN flag
        // and enables pooling/reuse of the responder connection
        let keep_conn = plan.keep_conn;
        // the responder target: an IP-literal TCP endpoint or a
        // unix-socket path (cf. the HTTP/1 pipeline — config-time
        // validation should have caught a bad spec, the 502 fallback
        // is defensive)
        let target = match FastcgiTarget::parse(&plan.target) {
            Some(t) => t,
            None => {
                ngx_core::ngx_warn!("fastcgi target parse failed: {}", plan.target);
                self.spawn_h2_preset_fail(shared, stream_id, req, 502);
                return;
            }
        };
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
        let req_buf = match build_request(&plan.params, &body, keep_conn) {
            Ok(b) => b,
            Err(BuildError::ParamsTooLarge) => {
                // cf. the vendor's "fastcgi request record is too big" ALERT
                ngx_core::ngx_warn!("fastcgi request record too big");
                self.spawn_h2_preset_fail(shared, stream_id, req, 500);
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
                self.spawn_h2_preset_fail(shared, stream_id, req, 502);
                return;
            }
        };
        debug_assert_eq!(sa_domain, domain);
        // reuse: with keep_conn, pop an idle pooled connection (already
        // connected) and send the request opening directly — skipping
        // the connect phase (cf. the HTTP/1 reuse path)
        let reuse_fd = pool_key
            .as_deref()
            .and_then(|k| self.pop_live_fastcgi_conn(k));
        if let Some(fd) = reuse_fd {
            let backend = H2Up::Fastcgi(Box::new(FastcgiSession {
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
            self.spawn_h2_stream_ready(
                shared,
                stream_id,
                req,
                backend,
                false,
                0,
                H2Op::UpstreamWrite,
                Vec::new(),
                Vec::new(),
                config::NextUpstreamPolicy::default(),
            );
            return;
        }
        // make_upstream_socket: socket/fcntl failure unified as -1 (fd
        // already closed internally) — blocking fds never enter the
        // io_uring path (cf. proxy_connect)
        let fd = make_upstream_socket(domain);
        if fd < 0 {
            ngx_core::ngx_warn!("fastcgi socket failed");
            self.spawn_h2_preset_fail(shared, stream_id, req, 502);
            return;
        }
        let backend = H2Up::Fastcgi(Box::new(FastcgiSession {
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
        self.spawn_h2_stream_ready(
            shared,
            stream_id,
            req,
            backend,
            false,
            0,
            H2Op::Connect,
            Vec::new(),
            Vec::new(),
            config::NextUpstreamPolicy::default(),
        );
    }

    /// Preset failure task (assembly failed before any upstream byte —
    /// the error frames go out directly, then finalize; cf. the
    /// resolve/socket failure presets of the proxy spawn path).
    fn spawn_h2_preset_fail(
        &mut self,
        shared: Arc<Mutex<H2Shared>>,
        stream_id: u32,
        req: ParsedRequest,
        status: u16,
    ) {
        self.spawn_h2_stream_ready(
            shared,
            stream_id,
            req,
            H2Up::Fastcgi(FastcgiSession::dummy()),
            true,
            status,
            H2Op::ClientWrite,
            Self::h2_error_frames(stream_id, status),
            Vec::new(),
            config::NextUpstreamPolicy::default(),
        );
    }

    /// Stream-task assembly + first registration (shared by the
    /// pooled-reuse / fresh-socket / preset-failure paths — mirrors
    /// upstream init's reuse/fresh dispatch).
    #[allow(clippy::too_many_arguments)]
    fn spawn_h2_stream_ready(
        &mut self,
        shared: Arc<Mutex<H2Shared>>,
        stream_id: u32,
        req: ParsedRequest,
        backend: H2Up,
        dead: bool,
        dead_status: u16,
        op: H2Op,
        out_pending: Vec<u8>,
        dns_candidates: Vec<SocketAddr>,
        retry: config::NextUpstreamPolicy,
    ) {
        let mut task = H2UpstreamStream {
            shared,
            stream_id,
            req,
            backend,
            dns_candidates,
            retry,
            op,
            hdr_sent: false,
            dead,
            dead_status,
            final_status: 0,
            final_headers: Vec::new(),
            end_stream_sent: false,
            out_pending,
            write_off: 0,
            relay_hold: Vec::new(),
            read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
            registry: self.registry.clone(),
            config: self.config.clone(),
        };
        // error preset path: lead_frames (first-feed SETTINGS) go first —
        // cf. the same-shape digestion of h2_begin_client_write
        if op != H2Op::Connect && !task.out_pending.is_empty() {
            let mut lead = {
                let mut sh = task.shared.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut sh.lead_frames)
            };
            if !lead.is_empty() {
                lead.append(&mut task.out_pending);
                task.out_pending = lead;
            }
        }
        let cookie = self.slab.insert(Task::H2Stream(Box::new(task)));
        match op {
            H2Op::Connect => self.register_h2_connect(cookie),
            H2Op::UpstreamWrite => self.register_h2_upstream_write(cookie),
            _ => self.register_h2_client_write(cookie),
        }
    }

    /// Error frames (HEADERS + DATA + END_STREAM — mirrors the h2
    /// presentation of special_response).
    fn h2_error_frames(stream_id: u32, status: u16) -> Vec<u8> {
        // built-in page convenience wrapper (protocol-error sites — no
        // error_page resolution; the request-scoped synthesized failures
        // go through `h2_error_frames_resp` with the resolved response)
        Self::h2_error_frames_resp(
            stream_id,
            &error_page(HttpVersion { major: 2, minor: 0 }, status, false),
        )
    }

    /// Frame pair (HEADERS + DATA with END_STREAM) for a synthesized
    /// response — the same wire rules as the complete-response path
    /// (connection-specific headers removed, lower-case field names).
    fn h2_error_frames_resp(stream_id: u32, resp: &HttpResponse) -> Vec<u8> {
        use crate::h2::frame::{flags, write_frame, FrameType};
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
        let mut out = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS,
            stream_id,
            &block,
            &mut out,
        );
        write_frame(
            FrameType::Data,
            flags::END_STREAM,
            stream_id,
            &resp.body,
            &mut out,
        );
        out
    }

    /// Stream-task failure path: HEADERS not sent → error frames;
    /// already sent → RST_STREAM (mirrors ngx_http_v2's stream
    /// error handling).
    fn h2_fail(&mut self, t: &mut H2UpstreamStream, status: u16) {
        self.h2_fail_wa(t, status, &[]);
    }

    /// The intercept-aware variant: `www_authenticate` carries the
    /// upstream challenge values appended on a 401 intercept (cf.
    /// ngx_http_upstream_intercept_errors copying u->headers_in.www_authenticate
    /// into r->headers_out).
    fn h2_fail_wa(&mut self, t: &mut H2UpstreamStream, status: u16, www_authenticate: &[String]) {
        use crate::h2::frame::{write_frame, FrameType};
        if t.hdr_sent {
            let mut p = Vec::with_capacity(4);
            p.extend_from_slice(&0x2u32.to_be_bytes()); // INTERNAL_ERROR
            write_frame(FrameType::RstStream, 0, t.stream_id, &p, &mut t.out_pending);
            t.dead = true;
            t.dead_status = t.final_status;
        } else {
            // synthesized failure before any response byte → error_page
            // interception (cf. ngx_http_upstream_finalize_request's
            // `!u->header_sent` → ngx_http_finalize_request →
            // ngx_http_special_response_handler): the list resolves
            // through the location inheritance chain; the server fallback
            // index + listener index ride in shared (cf. remote_addr)
            let version = HttpVersion { major: 2, minor: 0 };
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
            let orig = String::from_utf8_lossy(&t.req.line.uri).into_owned();
            let path = normalize(&t.req.line.uri, t.req.line.uri_flags)
                .ok()
                .map(|n| String::from_utf8_lossy(&n).into_owned());
            let loc = path
                .as_deref()
                .and_then(|p| self.config.find_location(server, p));
            let err_pages = self.config.effective_error_pages(server, loc);
            let mut resp = error_page(version, status, false);
            resp = self.apply_error_page(err_pages, resp, version, server, Some(&orig));
            // 401 intercept: the upstream WWW-Authenticate challenge rides along
            if status == 401 {
                for v in www_authenticate {
                    resp.headers.push(("WWW-Authenticate".into(), v.clone()));
                }
            }
            t.out_pending = Self::h2_error_frames_resp(t.stream_id, &resp);
            t.dead = true;
            t.dead_status = resp.status;
        }
        t.op = H2Op::ClientWrite;
        t.write_off = 0;
    }

    /// The proxy_intercept_errors decision for an h2 stream — the
    /// server/loc resolve the same way as h2_fail's error-page chain
    /// (the shared server_idx/listener_idx + the request's host/uri).
    fn h2_intercept_hit(&self, t: &H2UpstreamStream, status: u16) -> bool {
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
        Self::proxy_intercept_hit(&self.config, server, loc, status)
    }

    /// HEADERS frame construction + framing-mode init (once, after
    /// hdr_done — the proxy backend; the fastcgi streaming start builds
    /// its HEADERS from the [`HeadParser`] product — cf.
    /// `h2_fastcgi_stream_start`).
    fn h2_init_framing(&mut self, t: &mut H2UpstreamStream) {
        use crate::h2::frame::{flags, write_frame, FrameType};
        let (status, version, headers, body_expect) = match &t.backend {
            H2Up::Proxy(s) => {
                let sl = s.status.as_ref().expect("状态行已解析");
                (
                    sl.status,
                    sl.version,
                    proxy::filter_response_headers(&s.headers),
                    s.body_expect,
                )
            }
            H2Up::Fastcgi(_) => return, // proxy-only transition
        };
        t.final_status = status;
        t.final_headers = headers;
        // h2 wire rules: connection-specific headers removed (cf. the response_frames filtering)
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
        let framing = match body_expect {
            Some(BodyFraming::Length(n)) if n > 0 => Some(StreamFraming::Length { total: n }),
            Some(BodyFraming::Chunked) => Some(StreamFraming::Chunked(ChunkDecoder::new())),
            Some(BodyFraming::UntilClose) => Some(StreamFraming::UntilClose),
            _ => None, // None / Length(0): no body
        };
        let end_stream = framing.is_none();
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
        if let Some(f) = framing {
            if let H2Up::Proxy(s) = &mut t.backend {
                s.stream = Some(ProxyStreamState {
                    framing: f,
                    sent: 0,
                    finishing: false,
                    version,
                    status,
                    headers: t.final_headers.clone(),
                    keep_alive: false,
                });
            }
        }
    }

    /// DATA frame append with send-window gating (≤16384 chunking;
    /// cf. the ngx_http_v2_filter_module limit =
    /// min(h2c->send_window, stream->send_window)): the emission
    /// budget is the current credit — chunks consume it; an exhausted
    /// window parks the stream (the undelivered bytes are held in
    /// `relay_hold`, the conn task wakes the stream on the next
    /// WINDOW_UPDATE increase). END_STREAM rides the last chunk; a
    /// separately arriving termination is carried by a zero-length
    /// DATA (no credit — always allowed). Returns true when bytes
    /// remain held (the caller parks the stream).
    fn h2_append_data_frames(&mut self, t: &mut H2UpstreamStream, out: &[u8]) -> bool {
        use crate::h2::frame::{flags, write_frame, FrameType};
        const MAXF: usize = 16384;
        // merge the bytes held over from a previous park
        let data: Vec<u8> = if t.relay_hold.is_empty() {
            out.to_vec()
        } else {
            let mut v = std::mem::take(&mut t.relay_hold);
            v.extend_from_slice(out);
            v
        };
        let (finishing, total, sent) = t.relay_view().unwrap_or((false, None, 0));
        let length_done = total.map(|tot| sent >= tot).unwrap_or(false);
        let done = finishing || length_done;
        // one lock per emission call: the budget is consumed chunk by
        // chunk, the mirror/spent counters update once
        let mut budget = {
            let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.win_conn.min(sh.win_stream).max(0) as usize
        };
        let mut off = 0;
        while off < data.len() {
            let n = MAXF.min(data.len() - off).min(budget);
            if n == 0 {
                break;
            }
            let last = done && off + n >= data.len();
            write_frame(
                FrameType::Data,
                if last && !t.end_stream_sent {
                    flags::END_STREAM
                } else {
                    0
                },
                t.stream_id,
                &data[off..off + n],
                &mut t.out_pending,
            );
            if last {
                t.end_stream_sent = true;
            }
            budget -= n;
            off += n;
        }
        if off > 0 {
            // mirror decrement + truth-absorption counters (the conn
            // task absorbs the spend at the next feed)
            let mut sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.win_conn -= off as i32;
            sh.win_stream -= off as i32;
            sh.relay_spent_conn += off as i32;
            sh.relay_spent_stream += off as i32;
            sh.relay_spent_sid = t.stream_id;
        }
        if off < data.len() {
            t.relay_hold.extend_from_slice(&data[off..]);
        }
        if done && !t.end_stream_sent && data.is_empty() {
            // termination arriving alone (no new data): zero-length DATA END_STREAM
            write_frame(
                FrameType::Data,
                flags::END_STREAM,
                t.stream_id,
                b"",
                &mut t.out_pending,
            );
            t.end_stream_sent = true;
        }
        !t.relay_hold.is_empty()
    }

    /// Stream finalization: LOG phase (synthesized resp —
    /// sent_bytes semantics) → release busy → the queue continues
    /// with the next stream.
    fn h2_stream_complete(&mut self, t: H2UpstreamStream) {
        let status = if t.dead {
            t.dead_status
        } else {
            t.final_status
        };
        let sent = t.relay_view().map(|(_, _, sent)| sent).unwrap_or(0);
        let (shared, remote, next) = {
            let mut sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.busy = false;
            sh.active = 0;
            // window state cleanup (the parked flag cannot outlive the
            // stream; the spent counters ride to the next conn-task
            // feed for truth absorption)
            sh.win_blocked = false;
            sh.wake_cookie = None;
            // Priority scheduling selection (simplified scoped version of the ngx_http_v2
            // priority tree — dependency satisfaction + higher weight first)
            let next = sh.take_next_queued();
            match next {
                Some(ref q) => {
                    // the continuation re-takes the single-active-stream right:
                    // without this the queued stream ran with busy=false — later
                    // requests bypassed the queue gate (parallel streams on one
                    // conn), RST aborts missed the active check, and the idle
                    // sweep could mistake the conn for idle mid-request
                    sh.busy = true;
                    sh.active = q.stream_id;
                    sh.idle_since = None;
                }
                None => {
                    // idle transition (cf. the ngx_http_v2_handle_connection
                    // keepalive arm): stamp the reaping window — the sweep
                    // closes the conn after keepalive_timeout of idleness, or
                    // immediately while draining
                    sh.idle_since = Some(Instant::now());
                }
            }
            (t.shared.clone(), sh.remote_addr.clone(), next)
        };
        let mut lr = HttpResponse::new(HttpVersion { major: 2, minor: 0 }, status);
        lr.headers = t.final_headers.clone();
        lr.sent_bytes = Some(sent);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let log = t.registry.run_log(&LogCtx {
            req: &t.req,
            resp: &lr,
            remote_addr: &remote,
            now_secs: now,
            http: &t.config,
        });
        if let Some(line) = log {
            self.log_line_to_buf(&line);
        }
        // upstream fd into the pool (cf. the keepalive module pool conditions — frames
        // complete (not UntilClose) + upstream not closed + queue not full; after the
        // fd moves to the pool, sess.fd = -1 and Drop does not close it)
        let mut t = t;
        // A failed stream never returns its upstream connection to the
        // pool: the failure may have left the upstream mid-response (read
        // timeout with the backend still working, premature close,
        // malformed headers) — pooling it hands the backend's late
        // response to the next reuser as a corrupt response start (a
        // silent 502), and the armed read SQE would then complete on a
        // live pooled fd. Close instead — shutdown-first wakes any
        // armed read promptly, and the armed_reads registry keeps its
        // buffer alive until the CQE lands. cf. the nginx keepalive
        // module: only a cleanly completed upstream exchange is cached.
        if t.dead {
            t.backend.close_fd();
        }
        match &mut t.backend {
            H2Up::Proxy(sess) => {
                if let Some((host, port, cap)) = sess.pool_key.clone() {
                    let framing_ok = sess.body_expect != Some(BodyFraming::UntilClose);
                    let upstream_close = sess
                        .headers
                        .iter()
                        .any(|h| h.name == b"connection" && ci_contains(&h.value, b"close"));
                    if sess.fd >= 0
                        && framing_ok
                        && !upstream_close
                        && self.pool_has_room(cap, &host, port)
                    {
                        self.upstream_pool
                            .entry((host, port))
                            .or_default()
                            .push(sess.fd);
                        sess.fd = -1;
                    }
                }
            }
            H2Up::Fastcgi(sess) => {
                // the fastcgi pool (cf. the HTTP/1 finalize's clean-END_REQUEST
                // gate — only a cleanly completed exchange is cached; the
                // dead-stream close above already reset the fd)
                if let Some(key) = sess.pool_key.take() {
                    let clean = sess.stream.as_ref().map(|s| s.end_seen).unwrap_or(false);
                    if clean && sess.fd >= 0 && self.fastcgi_pool_has_room(FASTCGI_POOL_CAP, &key) {
                        self.fastcgi_pool.entry(key).or_default().push(sess.fd);
                        sess.fd = -1; // a pooled fd must not be closed by Drop
                    }
                }
            }
        }
        drop(t);
        if let Some(q) = next {
            self.spawn_h2_stream(shared, q);
        }
    }

    /// h2 stream-task CQE dispatch (mirrors ngx_http_v2 stream
    /// event handling).
    fn on_h2_stream(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut t = match Arc::try_unwrap(task) {
            Ok(Task::H2Stream(b)) => *b,
            Ok(_) | Err(_) => return,
        };
        // a real CQE means the kernel finished writing the armed read
        // buffer — release the retention entry; the synthetic ETIME
        // deadline keeps it (the read SQE may still complete late into
        // it — cf. armed_reads)
        if res != -libc::ETIME {
            self.armed_reads.remove(&cookie);
        }
        // abort check (RST_STREAM / connection closed): no more writes to the client fd
        if t.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .abort
            .load(Ordering::Relaxed)
        {
            return; // drop: upstream fd closed
        }
        match t.op {
            H2Op::Connect => {
                if res == 0 {
                    t.backend.set_sending();
                    t.op = H2Op::UpstreamWrite;
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_h2_upstream_write(nc);
                } else if res != -libc::ETIME
                    && Self::h2_failover_error_allowed(&t.retry)
                    && !t.dns_candidates.is_empty()
                {
                    // address-level failover (cf. the round_robin naddrs peer budget —
                    // multi-address = multi-peer; connect failure → retry the next address,
                    // 502 only when candidates are exhausted). The policy gate mirrors the
                    // ngx_http_upstream_next next_upstream class check: when the `error`
                    // class is off, no address switching. Deviation note: the tries/timeout
                    // budgets are not enforced on the DNS address-list path (deferred).
                    // Proxy-only in practice: the fastcgi targets are config-validated
                    // literals/unix sockets — the candidate list is always empty for them.
                    let next = t.dns_candidates.remove(0);
                    // close_fd: close and reset to -1 — when socket() fails later, Drop
                    // will not double-close the released number (review P2)
                    t.backend.close_fd();
                    let mut reconnected = false;
                    if let Ok((domain, sa, sa_len)) = to_sockaddr(next) {
                        // make_upstream_socket: fcntl failure abandons immediately (closes fd,
                        // returns -1) — blocking fds never enter the io_uring path
                        let fd = make_upstream_socket(domain);
                        if fd >= 0 {
                            t.backend.set_connecting(sa, sa_len, fd);
                            t.op = H2Op::Connect;
                            reconnected = true;
                        }
                    }
                    if reconnected {
                        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                        self.register_h2_connect(nc);
                        return;
                    }
                    let st = 502;
                    self.h2_fail(&mut t, st);
                    self.h2_begin_client_write(t);
                } else {
                    let st = if res == -libc::ETIME { 504 } else { 502 };
                    self.h2_fail(&mut t, st);
                    self.h2_begin_client_write(t);
                }
            }
            H2Op::UpstreamWrite => {
                if res >= 0 {
                    let done = t.backend.bump_req(res as usize);
                    if done {
                        t.op = H2Op::UpstreamRead;
                        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                        self.register_h2_upstream_read(nc);
                    } else {
                        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                        self.register_h2_upstream_write(nc);
                    }
                } else if res == -libc::EAGAIN {
                    // upstream socket buffer full → POLLOUT wait on the
                    // upstream fd, then resume the request-opening write
                    // (cf. ngx_retry_write — the same discipline over the
                    // upstream fd as the HTTP/1 write paths; the write is
                    // never dropped on a transient EAGAIN)
                    let fd = t.backend.fd();
                    t.op = H2Op::UpstreamWriteWait;
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_pollout(nc, fd);
                } else {
                    let st = if res == -libc::ETIME { 504 } else { 502 };
                    self.h2_fail(&mut t, st);
                    self.h2_begin_client_write(t);
                }
            }
            H2Op::UpstreamRead => {
                if res < 0 {
                    // timeout / IO error (backend-agnostic: 504 / 502 —
                    // headers already sent → RST, else the error frames)
                    let st = if res == -libc::ETIME { 504 } else { 502 };
                    self.h2_fail(&mut t, st);
                    self.h2_begin_client_write(t);
                    return;
                }
                // the backend split (the upstream machinery diverges —
                // cf. docs/h2-fastcgi.md D1)
                if matches!(t.backend, H2Up::Fastcgi(_)) {
                    self.on_h2_read_fastcgi(t, res);
                } else {
                    self.on_h2_read_proxy(t, res);
                }
            }
            H2Op::WindowWait => {
                // window wake (the conn task's NOP SQE on a WINDOW_UPDATE
                // increase — cf. the waiting-stream walk of ngx_http_v2):
                // re-check the credit and resume the relay; a stale wake
                // (credit gone again) re-parks under the fresh cookie
                self.h2_resume_or_park(t);
            }
            H2Op::WriteWait => {
                // POLLOUT wait over (client socket writable): resume the
                // interrupted client write — raw resubmission of the
                // remaining bytes (the TLS encryption pass of
                // register_h2_client_write applies to the first pass
                // only, where out_pending is still plaintext).
                if res <= 0 {
                    return; // conn gone — drop the task (abort-path cleanup)
                }
                t.op = H2Op::ClientWrite;
                let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                self.push_h2_client_write_sqe(nc);
            }
            H2Op::UpstreamWriteWait => {
                // upstream write backpressure over (POLLOUT on the
                // upstream fd): resume the interrupted request-opening
                // write — the remainder resubmits (req_off survives in
                // the session; the send deadline re-arms at registration)
                if res <= 0 {
                    return; // upstream gone — drop the task (session Drop closes the fd)
                }
                t.op = H2Op::UpstreamWrite;
                let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                self.register_h2_upstream_write(nc);
            }
            H2Op::ClientWrite => {
                if res == -libc::EAGAIN {
                    // client socket buffer full → POLLOUT wait, then
                    // resume the remaining frames (cf. ngx_retry_write —
                    // the relay write is never dropped on a transient
                    // EAGAIN)
                    let fd = {
                        let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
                        sh.client_fd
                    };
                    t.op = H2Op::WriteWait;
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_pollout(nc, fd);
                    return;
                }
                if res < 0 {
                    // client write failure (connection closed etc.): give up (abort path)
                    return;
                }
                t.write_off += res as usize;
                if t.write_off < t.out_pending.len() {
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_h2_client_write(nc);
                    return;
                }
                t.out_pending.clear();
                t.write_off = 0;
                if t.dead {
                    self.h2_stream_complete(t);
                    return;
                }
                // single-writer flush-on-behalf: conn-task deferred frames go first (cf. frame integrity)
                let deferred = {
                    let mut sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
                    if sh.pending_frames.is_empty() {
                        None
                    } else {
                        Some(std::mem::take(&mut sh.pending_frames))
                    }
                };
                if let Some(frames) = deferred {
                    t.out_pending = frames;
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_h2_client_write(nc);
                    return;
                }
                // park check: undelivered relay bytes → the send window
                // ran out mid-relay; wait for the reopen wake (END_STREAM
                // has not ridden — the finish decision must not fire yet).
                // The credit re-check inside matters: a WINDOW_UPDATE may
                // have been processed while this flush was in flight (the
                // feed syncs the mirror on every feed) — an unconditional
                // park would then set win_blocked after the wake check
                // had already passed, and no further wake would come
                // (the client consumed everything and has nothing left
                // to trigger an update).
                if !t.relay_hold.is_empty() {
                    self.h2_resume_or_park(t);
                    return;
                }
                // finalization decision
                let finish = match t.relay_view() {
                    None => true, // no-body response: finalize after HEADERS(END_STREAM)
                    Some((finishing, total, sent)) => {
                        finishing || total.map(|tot| sent >= tot).unwrap_or(false)
                    }
                };
                if finish {
                    self.h2_stream_complete(t);
                } else {
                    t.op = H2Op::UpstreamRead;
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_h2_upstream_read(nc);
                }
            }
        }
    }

    // ---- h2 read-CQE handlers (backend split — the upstream machinery
    // diverges; the h2 wire transitions are shared) ----

    /// Proxy read CQE: incremental parsing (`proxy_parse`) → the
    /// single-read Complete fast path / the intercept gates →
    /// `h2_init_framing` → the streaming relay (`stream_advance` + the
    /// gated DATA emission). Mirrors the HTTP/1 proxy read semantics.
    fn on_h2_read_proxy(&mut self, mut t: H2UpstreamStream, res: i32) {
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
    fn on_h2_read_fastcgi(&mut self, mut t: H2UpstreamStream, res: i32) {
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
    fn h2_fastcgi_stream_eligible(&self, t: &H2UpstreamStream) -> bool {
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
    fn h2_fastcgi_gzip_applies(&self, t: &H2UpstreamStream) -> bool {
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
    fn h2_fastcgi_sub_applies(&self, t: &H2UpstreamStream) -> bool {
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
    fn h2_fastcgi_stream_start(&mut self, mut t: H2UpstreamStream) {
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
    fn h2_fastcgi_complete(&mut self, mut t: H2UpstreamStream, stdout: Vec<u8>, stderr: Vec<u8>) {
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

    // ---- h2 stream-task SQE registration (cf. the same-shape register_proxy_*;
    // sockaddr/read_buf are all stable Box-heap addresses) ----

    fn register_h2_connect(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len, timeout) = match &*task {
            Task::H2Stream(b) => {
                let (fd, ptr, len) = b.backend.connect_parts();
                (fd, ptr, len, b.backend.timeouts().connect)
            }
            _ => return,
        };
        drop(task);
        let sqe = opcode::Connect::new(Fd(fd), ptr, len)
            .build()
            .user_data(cookie);
        // SAFETY: sockaddr lives on the session Box inside the task heap
        // (stable address).
        unsafe {
            self.ring.push(sqe);
        };
        self.arm_deadline(cookie, timeout, DeadlineKind::H2Connect);
    }

    fn register_h2_upstream_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len, timeout) = match &*task {
            Task::H2Stream(b) => {
                let (fd, ptr, len) = b.backend.write_parts();
                (fd, ptr, len, b.backend.timeouts().send)
            }
            _ => return,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: req_buf lives on the session Box inside the task heap
        // (stable address); no modification while the write is in flight
        // (the state-machine guarantee: req_off advances only after the
        // CQE).
        unsafe {
            self.ring.push(sqe);
        };
        self.arm_deadline(cookie, timeout, DeadlineKind::H2Send);
    }

    fn register_h2_upstream_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf, keep, timeout) = match &*task {
            Task::H2Stream(b) => (
                b.backend.fd(),
                b.read_buf.as_ptr() as *mut u8,
                b.read_buf.clone(),
                b.backend.timeouts().read,
            ),
            _ => return,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the target buffer is Arc-owned by the stream task and
        // kept alive by the armed_reads entry below until the read's CQE
        // is observed — a late completion after task teardown writes into
        // still-live memory (cf. ProxySession::read_buf).
        self.armed_reads.insert(cookie, keep);
        unsafe {
            self.ring.push(sqe);
        };
        self.arm_deadline(cookie, timeout, DeadlineKind::H2Read);
    }

    fn register_h2_client_write(&mut self, cookie: Cookie) {
        // TLS single-writer encryption (cf. ngx_ssl_write): out_pending plaintext frames →
        // rustls record replacement (write_off==0 discipline — the partial-write resubmission
        // path is already ciphertext, skipped). Shared rustls runs concurrently with the conn read path (busy single-writer)
        let need_tls = {
            let t = match self.slab.get(cookie) {
                Some(t) => t,
                None => return,
            };
            match &*t {
                Task::H2Stream(b) => {
                    b.write_off == 0
                        && !b.out_pending.is_empty()
                        && b.shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .tls
                            .is_some()
                }
                _ => false,
            }
        };
        let cookie = if need_tls {
            let task = match self.remove_task(cookie) {
                Some(t) => t,
                None => return,
            };
            let mut t = match Arc::try_unwrap(task) {
                Ok(Task::H2Stream(b)) => *b,
                _ => return,
            };
            let tls = {
                let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
                sh.tls.clone()
            };
            if let Some(tls) = tls {
                let mut rs = tls.lock().unwrap_or_else(|e| e.into_inner());
                {
                    let mut w = rs.writer();
                    let _ = std::io::Write::write_all(&mut w, &t.out_pending);
                }
                let mut enc = Vec::new();
                if rs.write_tls(&mut enc).is_err() {
                    ngx_core::ngx_warn!("h2 tls frame encrypt failed");
                    return; // give up: abort/close path (conn drop closes the fd)
                }
                t.out_pending = enc;
            }
            self.slab.insert(Task::H2Stream(Box::new(t)))
        } else {
            cookie
        };
        self.push_h2_client_write_sqe(cookie);
    }

    /// Raw client-write SQE resubmission (the remaining `out_pending`
    /// bytes): shared by register_h2_client_write (after its TLS pass)
    /// and the WriteWait resume — the encryption applies to the first
    /// pass only, where `out_pending` is still plaintext.
    fn push_h2_client_write_sqe(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::H2Stream(b) => {
                let fd = b.shared.lock().unwrap_or_else(|e| e.into_inner()).client_fd;
                let buf = &b.out_pending[b.write_off..];
                (fd, buf.as_ptr(), buf.len())
            }
            _ => return,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: out_pending lives on the task Box heap; the client fd borrows from conn
        // (abort-signal interception reuses the window — deviation note same as the existing write-path risk surface).
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// Window credit re-check → resume or park (shared by the
    /// window-wake resume and the post-flush park decision — cf. the
    /// waiting-stream walk of ngx_http_v2 re-evaluating the window at
    /// every step). Resume: re-emit the held bytes with the fresh
    /// credit; park: only when the credit is truly gone (a stale wake
    /// re-parks under the fresh cookie; an update processed while a
    /// write was in flight must not be missed by an unconditional
    /// park — the wake check of that feed had already passed).
    fn h2_resume_or_park(&mut self, mut t: H2UpstreamStream) {
        let credit = {
            let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.win_conn.min(sh.win_stream).max(0)
        };
        if credit > 0 {
            let parked = self.h2_append_data_frames(&mut t, &[]);
            if parked && t.out_pending.is_empty() {
                self.h2_park_window_wait(t);
                return;
            }
            self.h2_begin_client_write(t);
            return;
        }
        self.h2_park_window_wait(t);
    }

    /// Client-write registration (digests lead_frames first: the
    /// first feed's SETTINGS frame must go on the wire before stream
    /// frames — RFC 7540 §6.5; mirrors ngx_http_v2's init order).
    /// Park the stream task on an exhausted send window: the conn task
    /// wakes it with a NOP SQE when the window reopens (cf. the
    /// waiting-stream walk of ngx_http_v2's WINDOW_UPDATE resume). The
    /// undelivered bytes stay in `relay_hold`; END_STREAM has not
    /// ridden, so the finalization decision must not fire while parked.
    fn h2_park_window_wait(&mut self, t: H2UpstreamStream) {
        let shared = t.shared.clone();
        let mut t = t;
        t.op = H2Op::WindowWait;
        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
        let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.win_blocked = true;
        sh.wake_cookie = Some(nc);
    }

    fn h2_begin_client_write(&mut self, mut t: H2UpstreamStream) {
        let lead = {
            let mut sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            if sh.lead_frames.is_empty() {
                None
            } else {
                Some(std::mem::take(&mut sh.lead_frames))
            }
        };
        if let Some(mut lead) = lead {
            lead.append(&mut t.out_pending);
            t.out_pending = lead;
        }
        t.op = H2Op::ClientWrite;
        t.write_off = 0;
        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
        self.register_h2_client_write(nc);
    }

    // ---- proxy state machine (cf. the ngx_http_upstream.c phase subset) ----

    /// proxy start (mirrors ngx_http_proxy_handler →
    /// proxy_create_request → the connect phase): resolve → socket →
    /// Connect SQE. resolve/socket failure → 502 (mirrors the
    /// upstream failure path).
    fn start_proxy(
        &mut self,
        mut conn: HttpConn,
        pp: ProxyPassConfig,
        upstream_uri: Vec<u8>,
        timeouts: ProxyTimeouts,
        retry: config::NextUpstreamPolicy,
    ) {
        // per-field extraction instead of a whole-request clone: the
        // request stays owned by the conn and borrows are scoped to
        // their use sites (a clone duplicates every parsed
        // header/URI buffer on each proxy request)
        let method = conn
            .pending_request
            .as_ref()
            .expect("proxy 需暂存请求")
            .line
            .method;
        let body = if conn.proxy_body_store {
            mem::take(&mut conn.body_buf)
        } else {
            Vec::new()
        };
        // target resolution: named upstream → weighted round-robin picks an in-group server (cf.
        // ngx_http_upstream_get_round_robin_peer); literal host → DNS
        // resolve (deviation: blocking, first address; async c-ares deferred).
        let mut chosen_idx: Option<usize> = None;
        let mut hash_key: Option<Vec<u8>> = None;
        let (target_host, target_port): (String, u16) = match self.config.find_upstream(&pp.host) {
            Some(idx) => {
                // algorithm-dispatch selection (cf. each *_module method directive; health filtering
                // shared — all unavailable → 502 "no live upstreams")
                let alg = self.config.upstreams[idx].algorithm.clone();
                if let config::UpstreamAlgorithm::Hash { key } = &alg {
                    let req = conn.pending_request.as_ref().expect("proxy 需暂存请求");
                    hash_key = self.hash_key_bytes(key, req, conn.peer.ip());
                }
                match self.pick_peer(idx, hash_key.as_deref(), Some(conn.peer.ip())) {
                    Some(i) => {
                        let srv = &self.config.upstreams[idx].servers[i];
                        chosen_idx = Some(i);
                        (srv.host.clone(), srv.port)
                    }
                    None => {
                        ngx_core::ngx_warn!("no live upstreams");
                        self.proxy_upstream_failed(conn, 502);
                        return;
                    }
                }
            }
            None => (pp.host.clone(), pp.port),
        };
        // upstream keepalive: group configured with keepalive → pool key + capacity
        // (cf. ngx_http_upstream_keepalive_module; literal hosts have no pool)
        let pool_key: Option<(String, u16, usize)> = match self.config.find_upstream(&pp.host) {
            Some(idx) => {
                let u = &self.config.upstreams[idx];
                if u.keepalive > 0 {
                    Some((target_host.to_string(), target_port, u.keepalive))
                } else {
                    None
                }
            }
            None => None,
        };
        let keepalive = pool_key.is_some();
        // peer retry metadata (cf. ngx_http_upstream_test_next line 2571):
        // group = server-count budget (peer.tries); literal host = 1 (no retry);
        // attempts initial value 1 = the first peer selection already consumed
        let upstream_idx = self.config.find_upstream(&pp.host);
        let meta = PeerMeta {
            upstream_idx,
            peer_tries: upstream_idx
                .map(|i| self.config.upstreams[i].servers.len().max(1))
                .unwrap_or(1),
            attempts: 1,
            target: (target_host, target_port),
            retry,
            server_idx: chosen_idx,
            retry_start: None,
            hash_key: hash_key.clone(),
            remote_ip: Some(conn.peer.ip()),
        };
        // idle connection reuse (cf. the keepalive module pool-fetch path; stale dead
        // connection failure → proxy_next_retry silent reconnect)
        let idle = match &pool_key {
            Some((h, p, _)) => self.pop_idle_conn(h, *p),
            None => None,
        };
        // $proxy_host (cf. ngx_http_proxy_set_vars: URL host as-is —
        // for a named upstream that is the group name, cf. ngx_http_proxy_eval
        // line 1141 set_vars(&url)) + request construction
        let host = if self.config.find_upstream(&pp.host).is_some() {
            // named upstream: Host = group name (no port suffix — the no_port
            // semantics when the URL has no port)
            pp.host.clone()
        } else {
            proxy::proxy_host_header(&pp.host, pp.port)
        };
        let req_buf = {
            let req = conn.pending_request.as_ref().expect("proxy 需暂存请求");
            proxy::build_proxy_request(
                method,
                &upstream_uri,
                req.line.args.as_deref(),
                &req.headers,
                &host,
                &body,
                keepalive,
            )
        };
        // reuse path: skip connect (cf. the upstream init reuse branch)
        if let Some(fd) = idle {
            conn.proxy = Some(Box::new(ProxySession {
                sockaddr: unsafe { mem::zeroed() },
                sa_len: 0,
                fd,
                phase: ProxyPhase::Sending,
                read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
                req_buf,
                req_off: 0,
                resp_buf: Vec::new(),
                hdr_parser: HeadersParser::default(),
                sl_parser: StatusLineParser::new(),
                sl_fed: 0,
                status: None,
                status_consumed: 0,
                headers: Vec::new(),
                hdr_done: false,
                hdr_end: 0,
                body_expect: None,
                method,
                pool_key,
                timeouts,
                stream: None,
                meta,
                reused: true,
            }));
            self.proxy_send_request(conn);
            return;
        }
        self.proxy_begin(conn, req_buf, pool_key, timeouts, meta);
    }

    /// Target resolution dispatch (shared by the first attempt and
    /// dead-connection retries): IP literals connect directly;
    /// hostnames → DNS cache lookup (mirrors ngx_resolver's hit
    /// path: within the TTL, round-robin picks an address and
    /// connects) → misses suspend on async resolution (mirrors
    /// ngx_resolver: resolution never blocks the event loop).
    fn proxy_begin(
        &mut self,
        conn: HttpConn,
        req_buf: Vec<u8>,
        pool_key: Option<(String, u16, usize)>,
        timeouts: ProxyTimeouts,
        mut meta: PeerMeta,
    ) {
        let (target_host, target_port) = (meta.target.0.clone(), meta.target.1);
        match target_host.parse::<std::net::IpAddr>() {
            Ok(ip) => {
                let sa = match ip {
                    std::net::IpAddr::V4(v) => SocketAddr::new(v.into(), target_port),
                    std::net::IpAddr::V6(v) => SocketAddr::new(v.into(), target_port),
                };
                self.proxy_connect(conn, req_buf, pool_key, timeouts, sa, meta, false);
            }
            Err(_) => {
                // DNS cache hit (cf. the ngx_resolver cache path): rotation picks
                // an address and connects directly; the address count extends the peer_tries
                // budget (cf. round_robin line 519 naddrs — multi-address = multi-peer,
                // connect failure → retry rotates to the next address)
                if let Some((sa, naddrs)) = self.dns_cache.pick(&target_host) {
                    meta.peer_tries = meta.peer_tries.max(naddrs);
                    self.proxy_connect(conn, req_buf, pool_key, timeouts, sa, meta, false);
                    return;
                }
                let id = self.dns_seq;
                self.dns_seq = self.dns_seq.wrapping_add(1);
                if self
                    .dns_tx
                    .send(DnsJob {
                        id,
                        host: target_host,
                        port: target_port,
                    })
                    .is_err()
                {
                    ngx_core::ngx_warn!("dns resolver thread unavailable");
                    self.proxy_upstream_failed(conn, 502);
                    return;
                }
                // suspend and wait (cf. the ngx_resolver waiting queue)
                self.dns_waiters.insert(
                    id,
                    (
                        conn,
                        DnsWait {
                            req_buf,
                            pool_key,
                            timeouts,
                            meta,
                        },
                    ),
                );
            }
        }
    }

    /// DNS result collection (heartbeat polling — a simplification
    /// of ngx_resolver's event notification; deviation note: latency
    /// ≤ one heartbeat period). Success/failure continue into
    /// connect / 502 respectively (mirrors the ngx_resolve_name_done
    /// callback path).
    fn drain_dns(&mut self) {
        let mut done: Vec<DnsResult> = Vec::new();
        while let Ok(r) = self.dns_rx.try_recv() {
            done.push(r);
        }
        for res in done {
            // h2 stream-task waiter (cf. the ngx_resolve_name_done callback path)
            if let Some(w) = self.h2_dns_waiters.remove(&res.id) {
                let H2DnsWait {
                    shared,
                    stream_id,
                    req,
                    timeouts,
                    upstream_uri,
                    body,
                    retry,
                    pass_host,
                    pass_port,
                    target_host,
                    target_port,
                } = w;
                match res.result {
                    Ok((addrs, ttl)) => {
                        self.dns_cache.insert(&target_host, addrs.clone(), ttl);
                        match self.dns_cache.pick(&target_host) {
                            Some((sa, _naddrs)) => {
                                let candidates = self
                                    .dns_cache
                                    .all_fresh(&target_host)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .filter(|a| *a != sa)
                                    .collect();
                                self.spawn_h2_stream_connect(
                                    shared,
                                    stream_id,
                                    req,
                                    timeouts,
                                    upstream_uri,
                                    body,
                                    pass_host,
                                    pass_port,
                                    target_host,
                                    target_port,
                                    sa,
                                    candidates,
                                    retry,
                                );
                            }
                            None => {
                                ngx_core::ngx_warn!("h2 proxy resolve: no address");
                                self.spawn_h2_stream_ready(
                                    shared,
                                    stream_id,
                                    req,
                                    H2Up::Proxy(ProxySession::dummy()),
                                    true,
                                    502,
                                    H2Op::ClientWrite,
                                    Self::h2_error_frames(stream_id, 502),
                                    Vec::new(),
                                    config::NextUpstreamPolicy::default(),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        ngx_core::ngx_warn!("h2 proxy resolve failed: {}", e);
                        self.spawn_h2_stream_ready(
                            shared,
                            stream_id,
                            req,
                            H2Up::Proxy(ProxySession::dummy()),
                            true,
                            502,
                            H2Op::ClientWrite,
                            Self::h2_error_frames(stream_id, 502),
                            Vec::new(),
                            config::NextUpstreamPolicy::default(),
                        );
                    }
                }
                continue;
            }
            let (conn, wait) = match self.dns_waiters.remove(&res.id) {
                Some(v) => v,
                None => continue, // connection no longer exists (defensive: QUIT clearing etc.)
            };
            match res.result {
                Ok((addrs, ttl)) => {
                    let DnsWait {
                        req_buf,
                        pool_key,
                        timeouts,
                        mut meta,
                    } = wait;
                    // cache insert (cf. the ngx_resolver cache write — TTL =
                    // the `valid=` override or the response record TTL) + rotation pick
                    // (address count extends peer_tries — multi-address = multi-peer budget)
                    let host = meta.target.0.clone();
                    self.dns_cache.insert(&host, addrs.clone(), ttl);
                    match self.dns_cache.pick(&host) {
                        Some((sa, naddrs)) => {
                            meta.peer_tries = meta.peer_tries.max(naddrs);
                            self.proxy_connect(conn, req_buf, pool_key, timeouts, sa, meta, false);
                        }
                        None => {
                            ngx_core::ngx_warn!("proxy resolve: no address");
                            self.proxy_upstream_failed(conn, 502);
                        }
                    }
                }
                Err(e) => {
                    ngx_core::ngx_warn!("proxy resolve failed: {}", e);
                    self.proxy_upstream_failed(conn, 502);
                }
            }
        }
    }

    /// connect continuation (mirrors upstream init's connect stage):
    /// socket → non-blocking → Connect SQE. Shared by the direct-IP
    /// and DNS-completed paths.
    #[allow(clippy::too_many_arguments)]
    fn proxy_connect(
        &mut self,
        mut conn: HttpConn,
        req_buf: Vec<u8>,
        pool_key: Option<(String, u16, usize)>,
        timeouts: ProxyTimeouts,
        target: SocketAddr,
        meta: PeerMeta,
        reused: bool,
    ) {
        let method = conn
            .pending_request
            .as_ref()
            .map(|r| r.line.method)
            .unwrap_or(Method::Get);
        let domain = match target {
            SocketAddr::V4(_) => libc::AF_INET,
            SocketAddr::V6(_) => libc::AF_INET6,
        };
        // make_upstream_socket: socket/fcntl failure unified as -1 (fd already closed
        // internally) — blocking fds never enter the io_uring path (cf. ngx_nonblocking)
        let fd = make_upstream_socket(domain);
        if fd < 0 {
            ngx_core::ngx_warn!("proxy socket failed");
            self.proxy_upstream_failed(conn, 502);
            return;
        }
        let (sa_domain, sa, sa_len) = match to_sockaddr(target) {
            Ok(v) => v,
            Err(e) => {
                ngx_core::ngx_warn!("proxy sockaddr failed: {}", e);
                unsafe {
                    libc::close(fd);
                }
                self.proxy_upstream_failed(conn, 502);
                return;
            }
        };
        debug_assert_eq!(sa_domain, domain);
        // TCP_NODELAY already set by make_upstream_socket (cf. the nginx
        // tcp_nodelay default on — upstream connections)
        conn.proxy = Some(Box::new(ProxySession {
            sockaddr: sa,
            sa_len,
            fd,
            phase: ProxyPhase::Connecting,
            read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
            req_buf,
            req_off: 0,
            resp_buf: Vec::new(),
            hdr_parser: HeadersParser::default(),
            sl_parser: StatusLineParser::new(),
            sl_fed: 0,
            status: None,
            status_consumed: 0,
            headers: Vec::new(),
            hdr_done: false,
            hdr_end: 0,
            body_expect: None,
            method,
            pool_key,
            timeouts,
            stream: None,
            meta,
            reused,
        }));
        conn.state = ConnState::ProxyConnecting;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_proxy_connect(nc);
    }

    /// Connect-level failover gate for the h2 DNS path (cf.
    /// ngx_http_upstream_next's next_upstream class check): the
    /// `error` class must be enabled — `proxy_next_upstream off`
    /// (flags 0) disables address failover, mirroring the HTTP/1
    /// peer-retry gate.
    fn h2_failover_error_allowed(retry: &config::NextUpstreamPolicy) -> bool {
        retry.flags & config::FT_ERROR != 0
    }

    /// Dead-connection/failed-peer retry predicate (mirrors the
    /// ngx_http_upstream_test_next line-2571 gate + the
    /// next_upstream class-bit checks of ngx_http_upstream):
    /// → the class bit is not in the proxy_next_upstream flag set →
    ///   no retry (mirrors the flags & class check; default
    ///   error|timeout)
    /// → response headers not reached (status is None — the client
    ///   response cannot be rewritten)
    /// → budget gate (attempts < the tries directive value or the
    ///   peer budget + the error-class-only cached bump; mirrors
    ///   test_next's line-2596 tries > 1 check)
    /// → total-time budget (proxy_next_upstream_timeout; 0 =
    ///   unlimited)
    /// → non-idempotent methods (POST/LOCK/PATCH) are not retried
    ///   after the full request send unless the non_idempotent flag
    ///   is set (mirrors FT_NON_IDEMPOTENT)
    fn proxy_can_retry(sess: &ProxySession, class: u32) -> bool {
        sess.status.is_none()
            && sess.meta.retry.flags & class != 0
            && Self::proxy_retry_budget_ok(sess, class)
    }

    /// Cached-connection budget bump (cf. ngx_http_upstream_next:
    /// `if (u->peer.cached && ft_type == NGX_HTTP_UPSTREAM_FT_ERROR)
    /// u->peer.tries++` — the stale-keepalive silent reconnect).
    /// Single-server groups only (`peer_tries == 1`): the round-robin
    /// free branch zeroes `pc->tries` for a single peer and the
    /// balancer re-fetches the same server, so the bump restores
    /// exactly one reconnect attempt. Multi-server groups never
    /// bump: the round-robin tried mask
    /// (ngx_http_upstream_round_robin.c — each peer at most one try
    /// per request) already caps attempts at N distinct servers; an
    /// extra attempt would wrap the rotation back onto a tried peer,
    /// which nginx never does.
    fn proxy_cached_bump(reused: bool, class: u32, peer_tries: usize) -> usize {
        usize::from(reused && class == config::FT_ERROR && peer_tries == 1)
    }

    /// Retry budget check (shared by status-class retries): budget +
    /// total time + non-idempotent gate. `class` is the failure class
    /// driving the cached-connection bump (0 = none — the status-class
    /// path never bumps; cf. proxy_cached_bump).
    fn proxy_retry_budget_ok(sess: &ProxySession, class: u32) -> bool {
        let sent = sess.req_off >= sess.req_buf.len();
        let non_idem = sent
            && matches!(sess.method, Method::Post | Method::Lock | Method::Patch)
            && sess.meta.retry.flags & config::FT_NON_IDEMPOTENT == 0;
        if non_idem {
            return false;
        }
        let m = &sess.meta;
        // budget: the tries directive takes priority (0 = unlimited → peer budget).
        // The cached-connection bump (error class, single-server groups —
        // cf. proxy_cached_bump) adds the stale-reconnect attempt;
        // timeout / invalid-header / status classes get no extra attempt.
        let bump = Self::proxy_cached_bump(sess.reused, class, m.peer_tries);
        let budget = if m.retry.tries > 0 {
            m.retry.tries as usize
        } else {
            m.peer_tries + bump
        };
        if m.attempts >= budget as u32 {
            return false;
        }
        // total-time budget (proxy_next_upstream_timeout; 0 = unlimited)
        if m.retry.timeout > std::time::Duration::ZERO {
            if let Some(t0) = m.retry_start {
                if t0.elapsed() >= m.retry.timeout {
                    return false;
                }
            }
        }
        true
    }

    /// Status-class retry decision (mirrors ngx_http_upstream_next's
    /// FT_HTTP_xxx path: the response has not reached the client →
    /// retry on the next peer; the flag set contains the status and
    /// the budget allows it).
    fn proxy_status_retry_ok(sess: &ProxySession, status: u16) -> bool {
        let bit = match status {
            500 => config::FT_HTTP_500,
            502 => config::FT_HTTP_502,
            503 => config::FT_HTTP_503,
            504 => config::FT_HTTP_504,
            403 => config::FT_HTTP_403,
            404 => config::FT_HTTP_404,
            429 => config::FT_HTTP_429,
            _ => return false,
        };
        // status classes never get the cached-connection bump (the bump
        // is gated on FT_ERROR — cf. ngx_http_upstream_next); class 0 = none
        sess.meta.retry.flags & bit != 0 && Self::proxy_retry_budget_ok(sess, 0)
    }

    /// gzip applicability gate for the proxy streaming fast path (cf.
    /// the gzip filter header-filter guards: status set 200/403/404,
    /// GET method, no upstream Content-Encoding, content-type within
    /// gzip_types, client offers gzip). The streaming relay bypasses
    /// the response-filter chain that performs the compression, so an
    /// eligible response takes the buffered path instead — there the
    /// gzip filter compresses the whole body (cf. the
    /// ngx_http_gzip_filter buffering the upstream body). Unknown
    /// lengths (chunked / UntilClose) assume eligible; the buffered
    /// path re-checks gzip_min_length against the actual body.
    fn proxy_gzip_applies(&self, conn: &HttpConn, sess: &ProxySession) -> bool {
        let status_ok = sess
            .status
            .as_ref()
            .map(|s| matches!(s.status, 200 | 403 | 404))
            .unwrap_or(false);
        if !status_ok || sess.method != Method::Get {
            return false;
        }
        if sess
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(b"content-encoding"))
        {
            return false;
        }
        let (server, loc) = self.request_ctx(conn);
        let gz = self.config.effective_gzip(server, loc);
        let ct = sess
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(b"content-type"))
            .and_then(|h| std::str::from_utf8(&h.value).ok());
        let ae = conn
            .pending_request
            .as_ref()
            .and_then(|r| r.header("accept-encoding"));
        let body_len = match sess.body_expect {
            Some(BodyFraming::Length(n)) => n,
            _ => usize::MAX,
        };
        crate::gzip::should_compress(&gz, ct, body_len, ae)
    }

    /// sub_filter applicability gate for the streaming fast path
    /// (mirrors [`HttpServer::proxy_gzip_applies`]' resolution, but
    /// against the replacement module's activation guards: GET method +
    /// content-type within sub_filter_types — default text/html, the
    /// media-type segment participating). The streaming relay bypasses
    /// the response-filter chain that performs the replacement, so an
    /// active sub_filter takes the buffered path instead — there the
    /// replacement applies to the whole body (cf. docs/ISSUES.md).
    fn proxy_sub_applies(&self, conn: &HttpConn, sess: &ProxySession) -> bool {
        if sess.method != Method::Get {
            return false;
        }
        let (server, loc) = self.request_ctx(conn);
        let sf = self.config.effective_sub_filter(server, loc);
        if sf.subs.is_empty() {
            return false;
        }
        let ct = sess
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

    /// Failure health counting (mirrors
    /// ngx_http_upstream_free_round_robin_peer: FT_ERROR/TIMEOUT/
    /// INVALID_HEADER → peer->fails++ + checked = now; the exclusion
    /// condition is fails >= max_fails && now - checked <=
    /// fail_timeout (get_peer)). **Single-server groups never count
    /// failures** (mirrors the single branch's constant fails reset
    /// — stale-keepalive retries are unaffected by health marking).
    /// Connection-level failures count even when no retry follows
    /// (cf. ngx_http_upstream_next: free(NGX_PEER_FAILED) runs before
    /// the budget/flag checks); status-class retries count per the
    /// free state — 5xx → NGX_PEER_FAILED (fails++), 403/404 →
    /// NGX_PEER_NEXT (no count — cf. proxy_mark_success).
    fn proxy_mark_failure(&mut self, sess: &ProxySession) {
        if let (Some(ui), Some(si)) = (sess.meta.upstream_idx, sess.meta.server_idx) {
            if self.config.upstreams[ui].servers.len() <= 1 {
                return; // single: cf. the free fails-reset branch
            }
            let h = &mut self.peer_health[ui][si];
            h.fails += 1;
            // the window slides from the latest failure (cf. checked = now)
            h.down_since = Some(std::time::Instant::now());
        }
    }

    /// Health reset on success/non-failure outcomes (mirrors the
    /// free_round_robin_peer else branch — `if (peer->accessed <
    /// peer->checked) peer->fails = 0`: the reset applies when the peer
    /// was re-selected after its failure window expired (nginx
    /// refreshes `checked` at selection while `accessed` keeps the
    /// last-failure instant, so accessed < checked exactly on a
    /// post-expiry re-selection). A within-window success (selectable
    /// because fails < max_fails) keeps the accumulated fails — the
    /// approximation here tests the failure age against fail_timeout
    /// at reset time; nginx 1.27 has no byte-level availability model
    /// beyond this.
    fn proxy_mark_success(&mut self, sess: &ProxySession) {
        if let (Some(ui), Some(si)) = (sess.meta.upstream_idx, sess.meta.server_idx) {
            let srv = &self.config.upstreams[ui].servers[si];
            let h = &mut self.peer_health[ui][si];
            let reselected_after_expiry = match h.down_since {
                None => true, // never failed — the reset is a no-op anyway
                Some(t0) => t0.elapsed() >= srv.fail_timeout,
            };
            if reselected_after_expiry {
                h.fails = 0;
                h.down_since = None;
            }
        }
    }

    /// Execute a retry (after the proxy_can_retry predicate):
    /// consume sess (Drop closes the dead fd — mirrors
    /// ngx_close_connection), pick the next peer (round-robin
    /// advance within the group / a fresh connection to the same
    /// host for literal hosts) and redispatch.
    fn proxy_retry_next(&mut self, conn: HttpConn, sess: Box<ProxySession>, class: u32) {
        let meta0 = sess.meta.clone();
        // the carried budget keeps the single-server stale-reconnect bump
        // (cf. proxy_cached_bump) and never inflates a multi-server group
        // past its peer count (the tried-mask equivalent)
        let peer_tries =
            meta0.peer_tries + Self::proxy_cached_bump(sess.reused, class, meta0.peer_tries);
        let attempts = meta0.attempts + 1;
        // next peer: rotate within the group again (cf. the round_robin peer.get advance);
        // literal host → same-host reconnect (new connection; literals have no pool — pool_key is
        // always None)
        let mut chosen: Option<usize> = None;
        let (target, pool_key) = match meta0.upstream_idx {
            Some(idx) => {
                // health-filtered rotation (cf. the round_robin down/max_fails exclusion;
                // all unavailable → 502 "no live upstreams")
                match self.pick_peer(idx, meta0.hash_key.as_deref(), meta0.remote_ip) {
                    Some(i) => {
                        let srv = &self.config.upstreams[idx].servers[i];
                        let keepalive = self.config.upstreams[idx].keepalive;
                        let pk = if keepalive > 0 {
                            Some((srv.host.clone(), srv.port, keepalive))
                        } else {
                            None
                        };
                        chosen = Some(i);
                        ((srv.host.clone(), srv.port), pk)
                    }
                    None => {
                        ngx_core::ngx_warn!("no live upstreams");
                        drop(sess);
                        self.proxy_upstream_failed(conn, 502);
                        return;
                    }
                }
            }
            None => (meta0.target.clone(), None),
        };
        let req_buf = sess.req_buf.clone(); // request reuse (Host = group name/literal unchanged)
        let timeouts = sess.timeouts;
        let meta = PeerMeta {
            upstream_idx: meta0.upstream_idx,
            peer_tries,
            attempts,
            target,
            retry: meta0.retry,
            server_idx: chosen,
            hash_key: meta0.hash_key.clone(),
            remote_ip: meta0.remote_ip,
            // total-time budget base: the first retryable-failure moment (cf.
            // the proxy_next_upstream_timeout ngx_current_msec start)
            retry_start: meta0
                .retry_start
                .or_else(|| Some(std::time::Instant::now())),
        };
        drop(sess); // close the dead fd (cf. ngx_close_connection)
        ngx_core::ngx_warn!("upstream retry: attempt {}", attempts);
        self.proxy_begin(conn, req_buf, pool_key, timeouts, meta);
    }

    /// Connect CQE (mirrors the ngx_event_connect_peer callback).
    fn on_proxy_connect(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.proxy.take().expect("proxy 会话");
        if res == 0 {
            // connection established → send the upstream request (cf. ngx_http_upstream_send_request)
            sess.phase = ProxyPhase::Sending;
            sess.req_off = 0;
            conn.proxy = Some(sess);
            self.proxy_send_request(conn);
        } else if res == -libc::ETIME {
            // connect timeout (cf. proxy_connect_timeout → FT_TIMEOUT
            // retryable; budget exhausted → 504)
            ngx_core::ngx_warn!("proxy connect timeout");
            // cf. next(): free(FAILED) precedes the retry gate — always counts
            self.proxy_mark_failure(&sess);
            if Self::proxy_can_retry(&sess, config::FT_TIMEOUT) {
                self.proxy_retry_next(conn, sess, config::FT_TIMEOUT);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, 504);
        } else {
            // connect failure (cf. FT_ERROR retryable; budget exhausted → 502)
            ngx_core::ngx_warn!("proxy connect failed: {}", res);
            // cf. next(): free(FAILED) precedes the retry gate — always counts
            self.proxy_mark_failure(&sess);
            if Self::proxy_can_retry(&sess, config::FT_ERROR) {
                self.proxy_retry_next(conn, sess, config::FT_ERROR);
                return;
            }
            drop(sess); // close the upstream fd (cf. ngx_close_connection)
            self.proxy_upstream_failed(conn, 502);
        }
    }

    /// Upstream request send with a synchronous fast path (cf. the
    /// nginx send-request handler writing straight to the connected
    /// peer): a small request buffer is written inline to the upstream
    /// socket; when fully accepted the response read is armed directly
    /// — the write wave is skipped. Partial acceptance (EAGAIN) or
    /// oversized buffers fall back to the async Write SQE for the
    /// remainder.
    fn proxy_send_request(&mut self, mut conn: HttpConn) {
        let sync = match &conn.proxy {
            Some(s) if s.req_off == 0 && s.req_buf.len() <= SYNC_WRITE_MAX => {
                let (off, done) = Self::try_write_sync(s.fd, &s.req_buf);
                Some((off, done))
            }
            _ => None,
        };
        if let Some((off, done)) = sync {
            if let Some(s) = conn.proxy.as_mut() {
                s.req_off = off;
                if done {
                    s.phase = ProxyPhase::Receiving;
                }
            }
            conn.state = if done {
                ConnState::ProxyReceiving
            } else {
                ConnState::ProxySending
            };
            let nc = self.slab.insert(Task::Conn(conn));
            if done {
                self.register_proxy_read(nc);
            } else {
                self.register_proxy_write(nc);
            }
            return;
        }
        conn.state = ConnState::ProxySending;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_proxy_write(nc);
    }

    /// Upstream-write CQE (partial-write remainder resubmission,
    /// mirrors the ngx_writev_chain loop).
    fn on_proxy_write(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.proxy.take().expect("proxy 会话");
        if res >= 0 {
            sess.req_off += res as usize;
            let done = sess.req_off >= sess.req_buf.len();
            sess.phase = if done {
                ProxyPhase::Receiving
            } else {
                ProxyPhase::Sending
            };
            conn.proxy = Some(sess);
            conn.state = if done {
                ConnState::ProxyReceiving
            } else {
                ConnState::ProxySending
            };
            let nc = self.slab.insert(Task::Conn(conn));
            if done {
                self.register_proxy_read(nc);
            } else {
                self.register_proxy_write(nc);
            }
        } else if res == -libc::EAGAIN {
            // upstream socket buffer full → POLLOUT wait on the upstream
            // fd, then retry the remaining request bytes (cf.
            // ngx_retry_write — a transient EAGAIN is not a protocol
            // failure; req_off survives in the session)
            let fd = sess.fd;
            conn.proxy = Some(sess);
            conn.write_wait_from = Some(ConnState::ProxySending);
            conn.state = ConnState::WriteWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_pollout(nc, fd);
        } else if res == -libc::ETIME {
            // write timeout (cf. proxy_send_timeout → FT_TIMEOUT retryable;
            // budget exhausted → 504)
            ngx_core::ngx_warn!("proxy send timeout");
            // cf. next(): free(FAILED) precedes the retry gate — always counts
            self.proxy_mark_failure(&sess);
            if Self::proxy_can_retry(&sess, config::FT_TIMEOUT) {
                self.proxy_retry_next(conn, sess, config::FT_TIMEOUT);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, 504);
        } else {
            // write error (cf. FT_ERROR — incl. RST/EPIPE on reused dead connections;
            // budget exhausted → 502)
            ngx_core::ngx_warn!("proxy write error: {}", res);
            // cf. next(): free(FAILED) precedes the retry gate — always counts
            self.proxy_mark_failure(&sess);
            if Self::proxy_can_retry(&sess, config::FT_ERROR) {
                self.proxy_retry_next(conn, sess, config::FT_ERROR);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, 502);
        }
    }

    /// Upstream-read CQE (mirrors
    /// ngx_http_upstream_process_upstream). Streaming relay advance
    /// (mirrors ngx_http_upstream's length/chunked/close delivery
    /// states): extract relayable bytes from resp_buf per the
    /// framing mode → out (client framing not included).
    /// Ok(finishing) / Err(malformed upstream chunked).
    fn stream_advance(sess: &mut ProxySession, out: &mut Vec<u8>) -> Result<bool, ()> {
        let body_start = sess.hdr_end;
        let avail = sess.resp_buf.len().saturating_sub(body_start);
        if avail == 0 {
            return Ok(sess.stream.as_ref().map(|s| s.finishing).unwrap_or(false));
        }
        let st = sess.stream.as_mut().expect("流态");
        match &mut st.framing {
            StreamFraming::Length { total } => {
                let take = avail.min(*total - st.sent);
                if take == 0 {
                    return Ok(false);
                }
                out.extend_from_slice(&sess.resp_buf[body_start..body_start + take]);
                sess.resp_buf.drain(..body_start + take);
                st.sent += take;
                Ok(false)
            }
            StreamFraming::Chunked(dec) => {
                // decoder internal cache incomplete chunk — consume the usable region whole
                let r = dec.feed(&sess.resp_buf[body_start..], out);
                sess.resp_buf.drain(..body_start + avail);
                match r {
                    Ok(d) => {
                        st.sent += out.len();
                        if d {
                            st.finishing = true;
                        }
                        Ok(d)
                    }
                    Err(_) => Err(()),
                }
            }
            StreamFraming::UntilClose => {
                out.extend_from_slice(&sess.resp_buf[body_start..]);
                sess.resp_buf.drain(..);
                st.sent += out.len();
                Ok(false)
            }
        }
    }

    fn on_proxy_read(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.proxy.take().expect("proxy 会话");
        // a real CQE means the kernel finished writing the armed read
        // buffer — release the retention entry; the synthetic ETIME
        // deadline keeps it (the read SQE may still complete late into
        // it — cf. armed_reads)
        if res != -libc::ETIME {
            self.armed_reads.remove(&cookie);
        }
        // streaming forwarding period (cf. the ngx_http_upstream copy): no longer through the parse pipeline
        if sess.stream.is_some() {
            if res > 0 {
                let n = res as usize;
                // SAFETY: Read completed — the kernel no longer writes the
                // buffer; n <= READ_BUF_CAP
                let data: &[u8] = unsafe { std::slice::from_raw_parts(sess.read_buf.as_ptr(), n) };
                sess.resp_buf.extend_from_slice(data);
                let mut out: Vec<u8> = Vec::new();
                let advancing = Self::stream_advance(&mut sess, &mut out);
                match advancing {
                    Err(_) => {
                        // malformed upstream chunked: headers sent, cannot rewrite the status code → close connection
                        ngx_core::ngx_warn!("proxy upstream chunked malformed");
                        drop(sess);
                        return;
                    }
                    Ok(finishing) => {
                        let client_chunked = sess
                            .stream
                            .as_ref()
                            .map(|s| s.framing.client_chunked())
                            .unwrap_or(false);
                        let buf = stream_frame_buf(&out, client_chunked, finishing);
                        if !buf.is_empty() {
                            conn.write_buf = buf;
                            conn.write_off = 0;
                            conn.proxy = Some(sess);
                            self.encrypt_write_buf(&mut conn);
                            conn.state = ConnState::ProxyStreaming;
                            let nc = self.slab.insert(Task::Conn(conn));
                            self.register_write(nc);
                            return;
                        }
                    }
                }
                // defensive: no transferable bytes and not finished (should not reach — read registered only after write completes) → keep reading
                conn.proxy = Some(sess);
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_proxy_read(nc);
                return;
            }
            // res == 0: UntilClose → normal termination (terminating chunk into the write buffer);
            // otherwise (Length unmet / clunked unterminated) → upstream premature close
            let until_close = sess
                .stream
                .as_ref()
                .map(|s| matches!(s.framing, StreamFraming::UntilClose))
                .unwrap_or(false);
            if until_close {
                if let Some(st) = sess.stream.as_mut() {
                    st.finishing = true;
                }
                conn.write_buf = b"0\r\n\r\n".to_vec();
                conn.write_off = 0;
                conn.proxy = Some(sess);
                self.encrypt_write_buf(&mut conn);
                conn.state = ConnState::ProxyStreaming;
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_write(nc);
                return;
            }
            // res < 0: IO/timeout error. Headers already sent, cannot rewrite the status code → close connection
            // (cf. the ngx_http_upstream prematurely closed)
            ngx_core::ngx_warn!("proxy upstream interrupted during stream (res={})", res);
            drop(sess);
            return; // conn drop: close client/upstream fds
        }
        if res > 0 {
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes the
            // buffer; n <= READ_BUF_CAP
            let data: &[u8] = unsafe { std::slice::from_raw_parts(sess.read_buf.as_ptr(), n) };
            sess.resp_buf.extend_from_slice(data);
        } else if res < 0 {
            // read timeout → FT_TIMEOUT (cf. proxy_read_timeout); other IO
            // errors → FT_ERROR — both retryable (budget exhausted → 504/502)
            let timeout = res == -libc::ETIME;
            if timeout {
                ngx_core::ngx_warn!("proxy read timeout");
            } else {
                ngx_core::ngx_warn!("proxy read error: {}", res);
            }
            let class = if timeout {
                config::FT_TIMEOUT
            } else {
                config::FT_ERROR
            };
            // cf. next(): free(FAILED) precedes the retry gate — always counts
            self.proxy_mark_failure(&sess);
            if Self::proxy_can_retry(&sess, class) {
                self.proxy_retry_next(conn, sess, class);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, if timeout { 504 } else { 502 });
            return;
        }
        // eof (res==0) and response headers not reached → upstream premature close (cf.
        // process_header "upstream prematurely closed connection" →
        // FT_ERROR; the typical stale race on reused dead connections — retryable → silent reconnect)
        if res == 0 && sess.status.is_none() {
            // cf. next(): free(FAILED) precedes the budget/flag checks — the
            // failure counts even when no retry follows (and the outcome is
            // final: 502 — no INVALID_HEADER-class retry on an eof)
            self.proxy_mark_failure(&sess);
            if Self::proxy_can_retry(&sess, config::FT_ERROR) {
                self.proxy_retry_next(conn, sess, config::FT_ERROR);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, 502);
            return;
        }
        // eof (res==0) or new data → advance parsing
        match Self::proxy_parse(&mut sess, res == 0) {
            ProxyParseOutcome::NeedMore => {
                // streaming fast path (cf. the ngx_http_upstream copy delivery):
                // length/chunked/UntilClose + non-0.9 → body chunks sent directly
                // to the client — **all status codes** (cf. the nginx copy loop ignoring status
                // codes; ≥300 also streamed, proxy_intercept_errors defaults off
                // semantics — upstream error bodies pass through). Buffered forwarding kept as fallback:
                // None (204/304/1xx no body) / 0.9 / single-chunk complete arrival
                let eligible = sess.hdr_done
                    && match sess.body_expect {
                        Some(BodyFraming::Length(n)) => n > 0,
                        Some(BodyFraming::Chunked) | Some(BodyFraming::UntilClose) => true,
                        _ => false,
                    }
                    && sess
                        .status
                        .as_ref()
                        .map(|s| !s.version.is_09())
                        .unwrap_or(false)
                    // gzip-eligible (or sub_filter-active) responses take
                    // the buffered path: the streaming relay bypasses the
                    // response-filter chain that performs the compression
                    // / replacement (cf. proxy_gzip_applies /
                    // proxy_sub_applies)
                    && !self.proxy_gzip_applies(&conn, &sess)
                    && !self.proxy_sub_applies(&conn, &sess);
                if eligible {
                    // status-class retry at streaming start (cf.
                    // ngx_http_upstream_process_header: the status >= 300
                    // check runs at header-parse completion — test_next →
                    // next — before the body is relayed; a response that
                    // starts streaming takes the same decision as the
                    // buffered Complete path)
                    if let Some(st) = sess.status.as_ref() {
                        if Self::proxy_status_retry_ok(&sess, st.status) {
                            match st.status {
                                403 | 404 => self.proxy_mark_success(&sess),
                                _ => self.proxy_mark_failure(&sess),
                            }
                            // class 0: status classes never get the cached bump
                            self.proxy_retry_next(conn, sess, 0);
                            return;
                        }
                    }
                    // streaming delivery start: no failure count — the reset
                    // follows the conditional semantics (cf. proxy_mark_success)
                    self.proxy_mark_success(&sess);
                    // proxy_intercept_errors (cf. ngx_http_upstream_process_header:
                    // test_next → intercept_errors — the intercept runs before
                    // the body is relayed): discard the upstream response and
                    // take the special-response path for its status; a 401
                    // intercept carries the upstream WWW-Authenticate values
                    if let Some(status) = sess.status.as_ref().map(|s| s.status) {
                        let hit = {
                            let (server, loc) = self.request_ctx(&conn);
                            Self::proxy_intercept_hit(&self.config, server, loc, status)
                        };
                        if hit {
                            let wa: Vec<String> = sess
                                .headers
                                .iter()
                                .filter(|h| h.name.eq_ignore_ascii_case(b"www-authenticate"))
                                .map(|h| String::from_utf8_lossy(&h.value).into_owned())
                                .collect();
                            drop(sess);
                            if status == 401 && !wa.is_empty() {
                                self.proxy_upstream_failed_with(conn, status, &wa);
                            } else {
                                self.proxy_upstream_failed(conn, status);
                            }
                            return;
                        }
                    }
                    let sl = sess.status.as_ref().expect("状态行已解析");
                    let framing = match sess.body_expect {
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
                    let headers = proxy::filter_response_headers(&sess.headers);
                    let mut resp = HttpResponse::new(sl.version, sl.status);
                    resp.headers = headers.clone();
                    resp.keep_alive = keep_alive;
                    if client_chunked {
                        // client chunked (cf. ngx_http_chunked_filter;
                        // not duplicated when the upstream TE header was filtered and kept)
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
                    sess.stream = Some(ProxyStreamState {
                        framing,
                        sent: 0,
                        finishing: false,
                        version: sl.version,
                        status: sl.status,
                        headers,
                        keep_alive,
                    });
                    // first transfer batch (the body region among received bytes)
                    let mut out: Vec<u8> = Vec::new();
                    if Self::stream_advance(&mut sess, &mut out).is_err() {
                        ngx_core::ngx_warn!("proxy upstream chunked malformed");
                        drop(sess);
                        return;
                    }
                    sess.resp_buf.clear();
                    sess.hdr_end = 0; // during streaming the body region starts at offset 0
                    let client_chunked = sess
                        .stream
                        .as_ref()
                        .map(|s| s.framing.client_chunked())
                        .unwrap_or(false);
                    let finishing = sess.stream.as_ref().map(|s| s.finishing).unwrap_or(false);
                    let mut buf = hdr_bytes;
                    buf.extend_from_slice(&stream_frame_buf(&out, client_chunked, finishing));
                    conn.proxy = Some(sess);
                    conn.write_buf = buf;
                    conn.write_off = 0;
                    self.encrypt_write_buf(&mut conn);
                    conn.state = ConnState::ProxyStreaming;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_write(nc);
                    return;
                }
                conn.proxy = Some(sess);
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_proxy_read(nc);
            }
            ProxyParseOutcome::Complete(pc) => {
                // status-class retry (cf. the ngx_http_upstream_next
                // FT_HTTP_xxx path: response not delivered to client → switch peer and retry;
                // health marking per the free state: 403/404 → NGX_PEER_NEXT
                // (no failure count), 5xx → NGX_PEER_FAILED (fails++)).
                // The status comes from the parse product `pc` — the parse
                // takes the status line out of the session when assembling
                // the Complete product (sess.status is None here)
                if Self::proxy_status_retry_ok(&sess, pc.status) {
                    match pc.status {
                        403 | 404 => self.proxy_mark_success(&sess),
                        _ => self.proxy_mark_failure(&sess),
                    }
                    // class 0: status classes never get the cached bump
                    self.proxy_retry_next(conn, sess, 0);
                    return;
                }
                // response delivered: no failure count — the reset follows
                // the free_round_robin else branch's conditional semantics
                // (cf. proxy_mark_success)
                self.proxy_mark_success(&sess);
                // upstream keepalive pool insert (cf. the keepalive module: poolable
                // conditions = frames complete (not UntilClose) + upstream not closed +
                // queue not full); after the fd moves to the pool, sess.fd = -1 (Drop does not close)
                if let Some((host, port, cap)) = sess.pool_key.clone() {
                    let framing_ok = sess.body_expect != Some(BodyFraming::UntilClose);
                    let upstream_close = sess
                        .headers
                        .iter()
                        .any(|h| h.name == b"connection" && ci_contains(&h.value, b"close"));
                    if framing_ok && !upstream_close && self.pool_has_room(cap, &host, port) {
                        self.upstream_pool
                            .entry((host, port))
                            .or_default()
                            .push(sess.fd);
                        sess.fd = -1;
                    }
                }
                drop(sess);
                self.finish_proxy(conn, pc);
            }
            ProxyParseOutcome::BadGateway => {
                // malformed response headers (cf. FT_INVALID_HEADER — not in the default
                // error|timeout set; retried only when the flag is on)
                // cf. next(): the header-parse failure counts (free FAILED) even
                // when the flag is off; a body truncation after complete headers
                // goes through the copy loop's finalize branch instead — the
                // status-is-none gate already prevents its retry, and no failure
                // counts there (free(state 0) at finalize)
                if !sess.hdr_done {
                    self.proxy_mark_failure(&sess);
                }
                if Self::proxy_can_retry(&sess, config::FT_INVALID_HEADER) {
                    self.proxy_retry_next(conn, sess, config::FT_INVALID_HEADER);
                    return;
                }
                drop(sess);
                self.proxy_upstream_failed(conn, 502);
            }
        }
    }

    /// Streaming-relay client-write CQE (mirrors the
    /// ngx_http_upstream copy loop): partial writes resubmit; a
    /// chunk fully sent → continue reading upstream; total sent →
    /// finalize (upstream fd into the pool + LOG + keepalive/close).
    fn on_proxy_stream_write(&mut self, res: i32, cookie: Cookie) {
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
            conn.write_wait_from = Some(ConnState::ProxyStreaming);
            conn.state = ConnState::WriteWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_pollout(nc, fd);
            return;
        }
        if res < 0 {
            ngx_core::ngx_warn!("proxy stream client write error: {}", res);
            return; // conn/sess drop: close fd
        }
        let mut sess = conn.proxy.take().expect("proxy 会话");
        conn.write_off += res as usize;
        if conn.write_off < conn.write_buf.len() {
            // partial write: resubmit the remainder (cf. the ngx_writev_chain loop —
            // the copy loop keeps the upstream state across short writes)
            conn.proxy = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_write(nc);
            return;
        }
        conn.write_buf.clear();
        conn.write_off = 0;
        // completion decision: finishing (the chunked terminating chunk / UntilClose EOF queued
        // into the write buffer) or Length fully sent
        let finish = {
            let st = sess.stream.as_ref().expect("流态");
            st.finishing || st.framing.length().map(|t| st.sent >= t).unwrap_or(false)
        };
        if !finish {
            // continue reading upstream (the timeout re-arm is in register_proxy_read)
            conn.state = ConnState::ProxyReceiving;
            conn.proxy = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_proxy_read(nc);
            return;
        }
        // fully sent: upstream fd into the pool (cf. the keepalive module pool conditions — Length
        // framing is never UntilClose; an upstream close header does not enter the pool)
        if let Some((host, port, cap)) = sess.pool_key.clone() {
            let upstream_close = sess
                .headers
                .iter()
                .any(|h| h.name == b"connection" && ci_contains(&h.value, b"close"));
            if !upstream_close && self.pool_has_room(cap, &host, port) {
                self.upstream_pool
                    .entry((host, port))
                    .or_default()
                    .push(sess.fd);
                sess.fd = -1;
            }
        }
        let st = sess.stream.take().expect("流态");
        drop(sess);
        // client finalization: LOG phase (cf. the finalize logging; r->sent semantics via
        // the sent_bytes hint) + keepalive/close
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

    /// Incremental upstream-response parsing (mirrors
    /// process_status_line + ngx_http_parse_header_line + the
    /// upstream body framing handling).
    fn proxy_parse(sess: &mut ProxySession, eof: bool) -> ProxyParseOutcome {
        // 1. status line (cf. ngx_http_parse_status_line)
        if sess.status.is_none() {
            // streaming incremental validation: new bytes pass the state machine byte by byte — illegal → immediate 502
            // (no need to wait for a complete LF; cf. the process_status_line byte-by-byte semantics)
            if sess.sl_fed < sess.resp_buf.len() {
                match sess.sl_parser.feed(&sess.resp_buf[sess.sl_fed..]) {
                    Ok(StatusLineFeed::NeedMore) | Ok(StatusLineFeed::Line(_)) => {}
                    Err(_) => return ProxyParseOutcome::BadGateway,
                }
                sess.sl_fed = sess.resp_buf.len();
            }
            let first_lf = match sess.resp_buf.iter().position(|&b| b == b'\n') {
                Some(p) => p,
                None => {
                    return if eof {
                        ProxyParseOutcome::BadGateway
                    } else {
                        ProxyParseOutcome::NeedMore
                    }
                }
            };
            let (sl, consumed) = match parse_status_line(&sess.resp_buf[..=first_lf]) {
                Ok(v) => v,
                // first line complete but illegal → 502 (cf. the upstream protocol error)
                Err(_) => return ProxyParseOutcome::BadGateway,
            };
            sess.status = Some(sl);
            sess.status_consumed = consumed;
        }
        // 2. header block (cf. the ngx_http_process_header loop)
        if !sess.hdr_done {
            let hdr_end = match find_header_end(&sess.resp_buf, sess.status_consumed) {
                Some(e) => e,
                None => {
                    return if eof {
                        ProxyParseOutcome::BadGateway
                    } else {
                        ProxyParseOutcome::NeedMore
                    }
                }
            };
            let block = &sess.resp_buf[sess.status_consumed..hdr_end];
            match sess.hdr_parser.feed_progress(block) {
                (
                    HeadersFeed::Progress {
                        headers,
                        done: true,
                    },
                    _,
                ) => {
                    sess.headers.extend(headers);
                    sess.hdr_end = hdr_end;
                    sess.hdr_done = true;
                    let status = sess.status.as_ref().expect("状态行已解析").status;
                    sess.body_expect =
                        Some(proxy::body_framing(sess.method, status, &sess.headers));
                }
                _ => {
                    // theoretically unreachable: the block ends with a blank line → done; defensive NeedMore
                    return ProxyParseOutcome::NeedMore;
                }
            }
        }
        // 3. body framing decision (cf. the upstream length/chunked/close
        // decision). During incremental streaming the buffer is drained
        // per advance and `hdr_end` is reset to 0 — the batch body decode
        // must not re-run over a stale framing region (regression: a live
        // worker panic — misaligned chunked scan slicing out of bounds)
        if sess.stream.is_some() {
            return ProxyParseOutcome::NeedMore;
        }
        let expect = sess.body_expect.unwrap_or(BodyFraming::UntilClose);
        let body_start = sess.hdr_end;
        match expect {
            BodyFraming::None => {}
            BodyFraming::Length(n) => {
                if sess.resp_buf.len() < body_start + n {
                    return if eof {
                        ProxyParseOutcome::BadGateway
                    } else {
                        ProxyParseOutcome::NeedMore
                    };
                }
            }
            BodyFraming::Chunked => match decode_chunked(&sess.resp_buf[body_start..]) {
                Ok(_) => {}
                Err(ChunkedError::Truncated) => {
                    return if eof {
                        ProxyParseOutcome::BadGateway
                    } else {
                        ProxyParseOutcome::NeedMore
                    };
                }
                Err(_) => return ProxyParseOutcome::BadGateway,
            },
            BodyFraming::UntilClose => {
                if !eof {
                    return ProxyParseOutcome::NeedMore;
                }
            }
        }
        // completion: product assembly (cf. the hide_headers filtering + chunked decoding)
        let body = match expect {
            BodyFraming::None => Vec::new(),
            BodyFraming::Length(n) => sess.resp_buf[body_start..body_start + n].to_vec(),
            BodyFraming::Chunked => decode_chunked(&sess.resp_buf[body_start..])
                .map(|(b, _)| b)
                .unwrap_or_default(),
            BodyFraming::UntilClose => sess.resp_buf[body_start..].to_vec(),
        };
        let sl = sess.status.take().expect("状态行已解析");
        ProxyParseOutcome::Complete(ProxyComplete {
            version: sl.version,
            status: sl.status,
            headers: proxy::filter_response_headers(&sess.headers),
            body,
        })
    }

    /// Deliver the proxy response to the client (mirrors upstream
    /// finalize → the response filter chain).
    /// The proxy_intercept_errors decision (cf. ngx_http_upstream_intercept_errors,
    /// called from the header-processing path for status >= 300 after the
    /// retry check): on + the status contained in the resolved error_page
    /// list. Deviation: the intercept_404 sub-flag is memcached-only
    /// (ngx_http_memcached_module.c:628) — not applicable to proxy.
    fn proxy_intercept_hit(
        http: &HttpConfig,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
        status: u16,
    ) -> bool {
        status >= 300
            && http.effective_proxy_intercept_errors(server, loc)
            && http
                .effective_error_pages(server, loc)
                .iter()
                .any(|e| e.codes.contains(&status))
    }

    /// The (server, loc) of the conn's request cycle — the same
    /// resolution as proxy_upstream_failed (host → server via the
    /// default-server criterion; normalized uri → location).
    fn request_ctx<'a>(
        &'a self,
        conn: &'a HttpConn,
    ) -> (&'a ServerConfig, Option<&'a LocationConfig>) {
        let req = conn.pending_request.as_ref();
        let host = req
            .and_then(|r| r.header("host"))
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let server = self.config.find_server_in_group(
            self.listener_group(conn.listener_idx),
            host.as_deref(),
            self.default_idx_for(conn),
        );
        let loc = req
            .and_then(|r| normalize(&r.line.uri, r.line.uri_flags).ok())
            .map(|n| String::from_utf8_lossy(&n).into_owned())
            .as_deref()
            .and_then(|p| self.config.find_location(server, p));
        (server, loc)
    }

    fn finish_proxy(&mut self, conn: HttpConn, pc: ProxyComplete) {
        // proxy_intercept_errors (cf. ngx_http_upstream_intercept_errors —
        // the buffered twin of the streaming-start check): when the
        // directive is on and the status matches the resolved error_page
        // list, the upstream response is discarded and the request takes
        // the special-response path for the upstream status; a 401
        // intercept carries the upstream WWW-Authenticate values (cf. the
        // www_authenticate copy of ngx_http_upstream_intercept_errors)
        let intercept = {
            let (server, loc) = self.request_ctx(&conn);
            Self::proxy_intercept_hit(&self.config, server, loc, pc.status)
        };
        if intercept {
            let wa: Vec<String> = pc
                .headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("www-authenticate"))
                .map(|(_, v)| v.clone())
                .collect();
            if pc.status == 401 && !wa.is_empty() {
                self.proxy_upstream_failed_with(conn, pc.status, &wa);
            } else {
                self.proxy_upstream_failed(conn, pc.status);
            }
            return;
        }
        let req = conn.pending_request.as_ref();
        let body_only = req.map(|r| r.line.version.is_09()).unwrap_or(false);
        let mut resp = HttpResponse::new(pc.version, pc.status);
        resp.headers = pc.headers;
        resp.body = pc.body;
        // keepalive: client connection decision (cf. r->keepalive; upstream always
        // close, does not affect the client phase)
        resp.keep_alive = req.map(decide_keep_alive).unwrap_or(false);
        // response filter chain (cf. ngx_http_output_filter: the buffered
        // proxy completion runs the same filter chain as internally
        // generated responses — gzip / sub_filter apply to proxied
        // bodies too; the chain runs before the LOG phase so
        // $body_bytes_sent reflects the filtered body)
        if let Some(r) = req {
            let (server, loc) = self.request_ctx(&conn);
            let fctx = FilterCtx {
                req: r,
                http: &self.config,
                server,
                loc,
            };
            self.registry.run_filters(&fctx, &mut resp);
        }
        // No error_page postprocessing here: a real upstream response
        // (headers received) passes through as-is for any status — cf.
        // `proxy_intercept_errors` defaulting off (the streaming path
        // likewise ignores the status codes). error_page intercepts
        // only the server-synthesized failure statuses, which take the
        // special-response path in `proxy_upstream_failed` instead.
        // LOG phase (cf. NGX_HTTP_LOG_PHASE; module unconfigured → None)
        let log_line = match req {
            Some(r) => self.run_log_phase(&conn, r, &resp),
            None => None,
        };
        self.apply_response(conn, &resp, body_only, log_line);
    }

    /// upstream failure response (mirrors ngx_http_special_response
    /// built-in error pages + error_page post-processing):
    /// connection/IO errors → 502; phase timeouts → 504 (mirrors
    /// NGX_HTTP_GATEWAY_TIME_OUT). The upstream fd is already
    /// dropped by the caller. The synthesized status travels the
    /// special-response path (cf. ngx_http_upstream_finalize_request's
    /// `!u->header_sent` → ngx_http_finalize_request →
    /// ngx_http_special_response_handler): the error_page list
    /// resolves through the location inheritance chain (the request
    /// URI re-matches its dispatch-time location), an `=code`
    /// overwrite rewrites the status, and a `/uri` target serves the
    /// custom page.
    fn proxy_upstream_failed(&mut self, conn: HttpConn, status: u16) {
        self.proxy_upstream_failed_with(conn, status, &[]);
    }

    /// The intercepted/synthesized-failure variant: `www_authenticate`
    /// carries the upstream challenge values appended to the special
    /// response on a 401 intercept (cf. ngx_http_upstream_intercept_errors
    /// copying u->headers_in.www_authenticate into r->headers_out).
    fn proxy_upstream_failed_with(
        &mut self,
        conn: HttpConn,
        status: u16,
        www_authenticate: &[String],
    ) {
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
        // 401 intercept: the upstream WWW-Authenticate challenge rides
        // along (cf. ngx_http_upstream_intercept_errors's header copy)
        if status == 401 {
            for v in www_authenticate {
                resp.headers.push(("WWW-Authenticate".into(), v.clone()));
            }
        }
        // LOG phase (cf. NGX_HTTP_LOG_PHASE; module unconfigured → None)
        let log_line = match req {
            Some(r) => self.run_log_phase(&conn, r, &resp),
            None => None,
        };
        self.apply_response(conn, &resp, false, log_line);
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
    fn start_fastcgi(&mut self, mut conn: HttpConn, plan: FastcgiPlan) {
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
    fn register_fastcgi_connect(&mut self, cookie: Cookie) {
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
    fn on_fastcgi_connect(&mut self, res: i32, cookie: Cookie) {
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
    fn fastcgi_send_request(&mut self, mut conn: HttpConn) {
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
    fn register_fastcgi_write(&mut self, cookie: Cookie) {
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
    fn on_fastcgi_write(&mut self, res: i32, cookie: Cookie) {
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
    fn register_fastcgi_read(&mut self, cookie: Cookie) {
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
    fn on_fastcgi_read(&mut self, res: i32, cookie: Cookie) {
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
    fn fastcgi_stream_eligible(&self, conn: &HttpConn, sess: &FastcgiSession) -> bool {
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
    fn fastcgi_gzip_applies(&self, conn: &HttpConn, sess: &FastcgiSession) -> bool {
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
    fn fastcgi_sub_applies(&self, conn: &HttpConn, sess: &FastcgiSession) -> bool {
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
    fn fastcgi_stream_advance(sess: &mut FastcgiSession, out: &mut Vec<u8>) -> Result<bool, ()> {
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
    fn fastcgi_stream_start(&mut self, mut conn: HttpConn, mut sess: Box<FastcgiSession>) {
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
    fn on_fastcgi_stream_write(&mut self, res: i32, cookie: Cookie) {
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
    fn fastcgi_stream_finalize(&mut self, mut conn: HttpConn, mut sess: Box<FastcgiSession>) {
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
    fn finish_fastcgi(&mut self, conn: HttpConn, stdout: Vec<u8>, stderr: Vec<u8>) {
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
    fn fastcgi_failed(&mut self, conn: HttpConn, status: u16) {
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

    // ---- response pipeline ----

    /// Write the response into the connection (serialize + state
    /// transition + commit write).
    ///
    /// `body_only`: HTTP/0.9 requests — body only, no headers
    /// (mirrors nginx's header-filter behavior for
    /// `r->http_version == 9`).
    ///
    /// take-out-modify-reinsert: conn was already removed from the
    /// slab in on_read (the old cookie is stale); after mutation it
    /// is reinserted under a new cookie.
    fn apply_response(
        &mut self,
        mut conn: HttpConn,
        resp: &HttpResponse,
        body_only: bool,
        log_line: Option<String>,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        conn.write_buf = if body_only {
            resp.body.clone()
        } else {
            resp.serialize(now)
        };
        // 0.9 has no keepalive concept (cf. nginx: close after the 0.9 response)
        conn.keep_alive = resp.keep_alive && !body_only;
        conn.log_line = log_line;
        self.commit_write(conn);
    }

    /// Write commit (mirrors the ngx_write_chain submission): TLS
    /// encryption → Writing state → Write SQE. Shared by streamed
    /// file chunks and full responses.
    fn commit_write(&mut self, mut conn: HttpConn) {
        conn.write_off = 0;
        // TLS: response encryption (cf. the ngx_ssl write layer) — plaintext first into the
        // rustls send queue (writer), write_tls encrypts and produces records; ciphertext sent
        // via the write_buf mechanism (the Writing-state dispatch key unchanged)
        self.encrypt_write_buf(&mut conn);
        conn.state = ConnState::Writing;
        // synchronous fast path (cf. the nginx sendfile-off handler-context
        // writev): small responses are written straight to the non-blocking
        // socket; when fully accepted the completion transition runs inline —
        // the write wave is skipped. Partial acceptance (EAGAIN), hard errors,
        // TLS ciphertext and depth overflow (pipelined re-feed nesting) fall
        // through to the async Write SQE path.
        if conn.write_buf.len() <= SYNC_WRITE_MAX
            && conn.tls.is_none()
            && self.sync_write_depth < SYNC_WRITE_DEPTH_MAX
        {
            self.sync_write_depth += 1;
            if Self::try_sync_write(&mut conn) {
                self.write_complete(conn);
                self.sync_write_depth -= 1;
                return;
            }
            self.sync_write_depth -= 1;
        }
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_write(nc);
    }

    /// Synchronous socket-write attempt (cf. the nginx sendfile-off
    /// handler-context writev): loops write(2) on the non-blocking socket
    /// until the buffer is fully accepted or the socket buffer fills.
    /// EINTR is retried inline; EAGAIN / hard errors / peer close break out
    /// and let the async Write SQE surface the outcome identically (CQE
    /// res < 0 → close). Returns true iff the whole buffer was written
    /// synchronously; on partial writes `conn.write_off` reflects the
    /// accepted byte count for the async resubmission.
    fn try_sync_write(conn: &mut HttpConn) -> bool {
        let (off, done) = Self::try_write_sync(conn.fd, &conn.write_buf);
        conn.write_off = off;
        done
    }

    /// Synchronous write loop on a non-blocking fd (cf. the nginx
    /// handler-context writev): write(2) until the buffer is fully
    /// accepted or the socket buffer fills; EINTR is retried inline.
    /// Returns (accepted_bytes, fully_written) — the caller falls back
    /// to the async Write SQE for any remainder.
    fn try_write_sync(fd: RawFd, buf: &[u8]) -> (usize, bool) {
        let mut off = 0usize;
        while off < buf.len() {
            let n = unsafe {
                libc::write(
                    fd,
                    buf.as_ptr().add(off) as *const libc::c_void,
                    buf.len() - off,
                )
            };
            if n > 0 {
                off += n as usize;
                continue;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                _ => break,
            }
        }
        (off, off >= buf.len())
    }

    /// Write-completion transition (shared by the async Write CQE and the
    /// synchronous fast path in commit_write): streaming-file continuation
    /// (next chunk read / splice chain start) or response finalization.
    /// cf. the ngx_http output filter chain completion.
    fn write_complete(&mut self, mut conn: HttpConn) {
        // streaming file continued read (cf. the ngx_http output filter chain
        // read loop: write complete → next file chunk read)
        if let Some(f) = &conn.file_sess {
            // after remaining is exhausted, one more EOF read is needed to trigger the gzip trailer
            // (cf. the deflate finish timing)
            if f.remaining > 0 || (f.gzip.is_some() && !f.gz_done) {
                if f.splice.is_some() {
                    // splice chain start (file → pipe first chunk)
                    conn.state = ConnState::SpliceFile;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_splice_file(nc);
                } else {
                    conn.state = ConnState::FileReading;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_file_read(nc);
                }
                return;
            }
        }
        self.finish_response(conn);
    }

    /// Feed plaintext into the rustls send queue and drain the produced
    /// TLS records into `out_buf` (cf. the ngx_ssl_write encryption
    /// segment). rustls buffers plaintext with a per-connection limit
    /// (default 64 KiB) and truncates silently beyond it — `Writer::write`
    /// reports a short count, then `Ok(0)` once the buffer is full — so
    /// the feed loops: write → buffer full → `write_tls` drains the
    /// buffer → retry. A single bulk `write_all` would drop everything
    /// past the limit (the response would truncate mid-body). Returns
    /// false on a TLS error (the caller closes the response).
    fn tls_feed_and_drain(rs: &mut ServerConnection, plain: &[u8], out_buf: &mut Vec<u8>) -> bool {
        let mut off = 0usize;
        while off < plain.len() {
            let mut w = rs.writer();
            match std::io::Write::write(&mut w, &plain[off..]) {
                Ok(0) => {
                    // send buffer full → drain the queued records, freeing space
                    if rs.write_tls(out_buf).is_err() {
                        return false;
                    }
                }
                Ok(n) => off += n,
                Err(_) => return false,
            }
        }
        // final drain: remaining queued plaintext → records
        rs.write_tls(out_buf).is_ok()
    }

    /// write_buf plaintext → TLS encryption (mirrors ngx_ssl_write;
    /// passthrough without TLS).
    fn encrypt_write_buf(&mut self, conn: &mut HttpConn) {
        if let Some(tls) = conn.tls.as_mut() {
            tls.out_buf.clear();
            tls.write_off = 0;
            {
                let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                let ok = Self::tls_feed_and_drain(&mut rs, &conn.write_buf, &mut tls.out_buf);
                if !ok {
                    ngx_core::ngx_warn!("tls write error");
                    conn.write_buf.clear();
                } else {
                    conn.write_buf = std::mem::take(&mut tls.out_buf);
                }
            }
        }
    }

    /// Body-fully-read dispatch (mirrors the
    /// ngx_http_read_client_request_body completion callback): proxy
    /// plan → the upstream pipeline (the stored body is the forward
    /// source); content response → response finalization. Decision
    /// products are stored into conn by the phase engine during
    /// request-header completion (mirrors ngx_http_request_t
    /// carrying the content handler's decision result).
    fn body_complete(&mut self, mut conn: HttpConn) {
        let (plan, resp, fplan) = (
            conn.pending_plan.take(),
            conn.pending_resp.take(),
            conn.pending_fastcgi.take(),
        );
        match (plan, resp, fplan) {
            (Some(plan), _, _) => self.start_proxy(
                conn,
                plan.pass,
                plan.upstream_uri,
                plan.timeouts,
                plan.retry,
            ),
            (None, _, Some(fplan)) => self.start_fastcgi(conn, fplan),
            (None, Some(resp), _) => {
                let req = conn.pending_request.take().expect("body 阶段有暂存请求");
                self.finalize_response(conn, &req, resp);
            }
            (None, None, None) => {
                // defensive: no resolution product (phase resolution always produces Proxy,
                // Fastcgi or Response, theoretically unreachable) → 500
                let req = conn.pending_request.take().expect("body 阶段有暂存请求");
                let resp = error_page(req.line.version, 500, false);
                self.finalize_response(conn, &req, resp);
            }
        }
    }

    /// Response post-processing chain (mirrors core's handler
    /// post-processing + the output filter chain): error_page →
    /// response filters (module registry: gzip etc.) → HEAD body
    /// semantics. server/loc are re-derived (simplification:
    /// request-cycle context recomputed — same source as the
    /// original serve_response; module phase decision products
    /// already include content responses).
    fn postprocess_response(
        &self,
        req: &ParsedRequest,
        mut resp: HttpResponse,
        default_idx: usize,
        listener_idx: usize,
    ) -> HttpResponse {
        let version = req.line.version;
        let normalized = match normalize(&req.line.uri, req.line.uri_flags) {
            Ok(n) => n,
            // defensive: headers already normalized in the header phase (failing here can only be a
            // missing resolution product) → 400
            Err(_) => return error_page(version, 400, false),
        };
        // zero-copy UTF-8 views (same as the header-phase derivation)
        let path = utf8_view(&normalized);
        let path_str = path.as_ref();
        let host = req.header("host").map(utf8_view);
        let server = self.config.find_server_in_group(
            self.listener_group(listener_idx),
            host.as_deref(),
            default_idx,
        );
        let loc = self.config.find_location(server, path_str);

        // error_page postprocessing (cf. ngx_http_special_response_handler:
        // status hit in config → internal error page / external redirect; only one
        // layer, a failing target falls back to the built-in page — cf. recursive_error_pages off)
        if resp.status >= 400 {
            let err_pages = self.config.effective_error_pages(server, loc);
            if !err_pages.is_empty() {
                resp = self.apply_error_page(err_pages, resp, version, server, Some(path_str));
            }
        }

        // response filter chain (cf. ngx_http_output_filter: gzip module etc. —
        // registry order)
        let fctx = FilterCtx {
            req,
            http: &self.config,
            server,
            loc,
        };
        self.registry.run_filters(&fctx, &mut resp);

        // streaming file + gzip applicable → streaming-compression flag (cf. ngx_http_gzip_
        // filter: content_length cleared → the header filter appends
        // Transfer-Encoding: chunked; the file source is kept — the read loop feeds
        // the encoder incrementally, constant memory)
        if let Some(f) = &resp.file {
            let gz = self.config.effective_gzip(server, loc);
            let ct = resp
                .headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("Content-Type"))
                .map(|(_, v)| v.as_str());
            // status set cf. the gzip filter header filter chain (200/403/404 — 206
            // Range not compressed)
            let applies = req.line.method == Method::Get
                && matches!(resp.status, 200 | 403 | 404)
                && !resp
                    .headers
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case("Content-Encoding"))
                && crate::gzip::should_compress(
                    &gz,
                    ct,
                    f.len as usize,
                    req.header("accept-encoding"),
                );
            if applies {
                // explicit CL removed + chunked appended (cf. the gzip chain's
                // content_length-clearing semantics)
                resp.headers
                    .retain(|(n, _)| !n.eq_ignore_ascii_case("content-length"));
                resp.headers
                    .push(("Transfer-Encoding".into(), "chunked".into()));
                resp.headers
                    .push(("Content-Encoding".into(), "gzip".into()));
                // Vary (cf. the gzip_vary directive — same semantics as gzip_filter)
                if gz.vary {
                    resp.headers.push(("Vary".into(), "Accept-Encoding".into()));
                }
                if let Some(ff) = resp.file.as_mut() {
                    ff.gzip_level = Some(gz.comp_level);
                }
            }
            // sendfile gate (cf. ngx_http_core_module: default off) — when gzip
            // applies, compression needs user-space copies; mutually exclusive
            let sf = self.config.effective_sendfile(server, loc);
            if let Some(ff) = resp.file.as_mut() {
                ff.sendfile = sf && ff.gzip_level.is_none();
            }
        }

        // HEAD: empty body + Content-Length = original size (cf. the header_only
        // semantics: the length header is kept, the body is not sent; 304 exception —
        // no CL / no body; streaming file: length = planned send bytes. An existing
        // CL (static 200/206 path) → updated in place, avoiding a duplicate header)
        if req.line.method == Method::Head && resp.status != 304 {
            let len = match &resp.file {
                Some(f) => f.len as usize,
                None => resp.body.len(),
            };
            resp.body.clear();
            match resp
                .headers
                .iter_mut()
                .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            {
                Some((_, v)) => *v = len.to_string(),
                None => resp
                    .headers
                    .push(("Content-Length".into(), len.to_string())),
            }
        }
        resp
    }

    /// Response finalization (mirrors the request-cycle tail:
    /// post-processing chain → LOG phase → write-out). Log line
    /// content is produced by the access_log module's LOG handler;
    /// file writing/buffering is a transport-layer responsibility
    /// (log_file/log_buf).
    fn finalize_response(&mut self, conn: HttpConn, req: &ParsedRequest, resp: HttpResponse) {
        let mut resp =
            self.postprocess_response(req, resp, self.default_idx_for(&conn), conn.listener_idx);
        // LOG phase (cf. NGX_HTTP_LOG_PHASE: ngx_http_log_handler
        // finalize logging)
        let log_line = self.run_log_phase(&conn, req, &resp);
        let body_only = req.line.version.is_09();
        // streaming file (cf. the ngx_http output filter chain file source:
        // io_uring async reads, chunked send) — the source is taken out of
        // the response (no clone: the struct + PathBuf copy per file
        // response is pure overhead; every arm below clears resp.file
        // anyway, and the no-file path falls through unchanged)
        if let Some(f) = resp.file.take() {
            // HEAD / empty file: headers only (CL explicit = len; body not sent)
            if req.line.method == Method::Head || f.len == 0 {
                let mut r = resp;
                r.file = None;
                self.apply_response(conn, &r, body_only, log_line);
                return;
            }
            // synchronous fast path for small bodies (cf. the nginx sendfile-off
            // static handler doing its file IO in the handler context): the body
            // is read inline here, so the response leaves as a single write wave
            // instead of the chunked read/write waves of the streaming path.
            // Read failure → 404 (mirrors the streaming path's open-failure
            // semantics, log phase re-run on the error response).
            if f.len <= SYNC_FILE_MAX && f.gzip_level.is_none() && !f.sendfile {
                // read through the carried handle when present (the
                // open-first carrier — one path walk per request);
                // None → the path-based read
                let read = match f.fh.as_ref() {
                    Some(fh) => static_mod::read_at_all(fh, f.offset, f.len),
                    None => static_mod::read_range(&f.path, f.offset, f.len),
                };
                match read {
                    Ok(data) => {
                        let mut r = resp;
                        r.file = None;
                        r.body = data;
                        self.apply_response(conn, &r, body_only, log_line);
                    }
                    Err(e) => {
                        ngx_core::ngx_warn!(
                            "static fast-path read {} failed: {}",
                            f.path.display(),
                            e
                        );
                        let mut r = error_page(req.line.version, 404, resp.keep_alive);
                        let ll = self.run_log_phase(&conn, req, &r);
                        r.keep_alive = resp.keep_alive;
                        self.apply_response(conn, &r, body_only, ll);
                    }
                }
                return;
            }
            self.start_file_stream(conn, resp, body_only, log_line, f, req);
            return;
        }
        self.apply_response(conn, &resp, body_only, log_line);
    }

    /// Streamed file-send startup (mirrors the ngx_http output
    /// filter chain's file-source open + read loop): open fd →
    /// header write-out → FileReading read loop. open failure
    /// (permissions etc.) → 404 (mirrors the legacy synchronous-read
    /// failure semantics).
    fn start_file_stream(
        &mut self,
        mut conn: HttpConn,
        resp: HttpResponse,
        body_only: bool,
        log_line: Option<String>,
        mut f: crate::response::StreamedFile,
        req: &ParsedRequest,
    ) {
        // the carried handle (open-first carrier of the handler
        // context) transfers ownership of its raw fd to the FileSess
        // (which closes it with libc::close at session end — the
        // existing discipline); the handle is forgotten so its Drop
        // does not double-close. None → open by path here.
        let fd = match f.fh.take() {
            Some(fh) => {
                use std::os::unix::io::AsRawFd;
                let fd = fh.as_raw_fd();
                std::mem::forget(fh);
                fd
            }
            None => unsafe {
                let c_path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(
                    f.path.as_os_str(),
                ))
                .expect("路径无 NUL");
                libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC, 0)
            },
        };
        if fd < 0 {
            ngx_core::ngx_warn!(
                "open {} failed: {}",
                f.path.display(),
                std::io::Error::last_os_error()
            );
            let mut r = crate::response::error_page(req.line.version, 404, resp.keep_alive);
            let ll = self.run_log_phase(&conn, req, &r);
            r.keep_alive = resp.keep_alive;
            self.apply_response(conn, &r, body_only, ll);
            return;
        }
        // streaming gzip encoder build (failure → 404 — the headers already declared
        // Content-Encoding; falling back to plaintext would break the protocol)
        let gz_stream = match f.gzip_level {
            Some(lvl) => match GzStream::new(lvl) {
                Ok(g) => Some(g),
                Err(e) => {
                    ngx_core::ngx_warn!("gzip encoder init failed: {}", e);
                    unsafe {
                        libc::close(fd);
                    }
                    let mut r = crate::response::error_page(req.line.version, 404, resp.keep_alive);
                    let ll = self.run_log_phase(&conn, req, &r);
                    r.keep_alive = resp.keep_alive;
                    self.apply_response(conn, &r, body_only, ll);
                    return;
                }
            },
            None => None,
        };
        // splice zero-copy applicability (cf. the ngx_sendfile gates: not TLS
        // (encryption needs user-space copies) / not gzip (compression needs copies) /
        // not the 0.9 headerless path / non-empty body)
        let splice = if f.sendfile && conn.tls.is_none() && !body_only && f.len > 0 {
            let mut fds = [-1i32; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
                // start positioning (off_in = -1 uses the fd's current position — Range scenario)
                if f.offset > 0 {
                    unsafe {
                        libc::lseek(fd, f.offset as libc::off_t, libc::SEEK_SET);
                    }
                }
                Some(SpliceSess {
                    pipe_in: fds[1],  // write end (file → pipe target)
                    pipe_out: fds[0], // read end (pipe → client source)
                    pending: 0,
                })
            } else {
                ngx_core::ngx_warn!("splice pipe failed: {}", io::Error::last_os_error());
                None
            }
        } else {
            None
        };
        conn.file_sess = Some(FileSess {
            fd,
            offset: f.offset,
            remaining: f.len,
            read_buf: vec![0u8; FILE_READ_CAP].into_boxed_slice(),
            gzip: gz_stream,
            gz_done: false,
            splice,
        });
        // headers (0.9 body_only → no headers); empty body → serialize is the headers
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        conn.write_buf = if body_only {
            Vec::new()
        } else {
            resp.serialize(now)
        };
        conn.keep_alive = resp.keep_alive && !body_only;
        conn.log_line = log_line;
        self.commit_write(conn);
    }

    /// Weighted round-robin selection (server index within the
    /// group; mirrors ngx_http_upstream_get_round_robin_peer —
    /// scheduling state advances with requests).
    fn rr_pick(&mut self, idx: usize) -> usize {
        let weights: Vec<u32> = self.config.upstreams[idx]
            .servers
            .iter()
            .map(|s| s.weight)
            .collect();
        rr_pick(&weights, &mut self.rr_state[idx])
    }

    /// Health-filtered round-robin selection (mirrors round_robin's
    /// down/max_fails exclusion: the down flag is permanently
    /// unavailable; the fail_timeout window expiring auto-recovers —
    /// fails reset lazily, mirroring the ngx_time expiry check);
    /// all unavailable → None (the caller answers 502 "no live
    /// upstreams"). Deviation: when unavailable peers exist, a
    /// simple modulo rotation is used (weighted state does not
    /// participate — simplified selection order for the down
    /// scenario).
    fn rr_pick_live(&mut self, idx: usize) -> Option<usize> {
        let avail: Vec<usize> = {
            let servers = &self.config.upstreams[idx].servers;
            let health = &mut self.peer_health[idx];
            let mut avail = Vec::with_capacity(servers.len());
            for (i, s) in servers.iter().enumerate() {
                if !peer_excluded(&health[i], s) {
                    avail.push(i);
                }
            }
            avail
        };
        if avail.is_empty() {
            return None;
        }
        if avail.len() == self.config.upstreams[idx].servers.len() {
            return Some(self.rr_pick(idx));
        }
        // unavailable peers exist: simple modulo rotation (cursor shared with last)
        let n = avail.len();
        let i = avail[self.rr_state[idx].last % n];
        self.rr_state[idx].last = (self.rr_state[idx].last + 1) % n;
        Some(i)
    }

    /// FNV-1a 32-bit hash (mirrors the scheduling modules' hash
    /// function choices — deviation: nginx uses murmur/xxhash-family
    /// hashes; this project substitutes dependency-free FNV-1a).
    fn fnv1a(bytes: &[u8]) -> u32 {
        let mut h: u32 = 0x811c9dc5;
        for &b in bytes {
            h ^= b as u32;
            h = h.wrapping_mul(0x01000193);
        }
        h
    }

    /// hash key variable resolution (mirrors
    /// ngx_http_upstream_hash_module's key — deviation: restricted
    /// to the variable subset $uri/$request_uri/$remote_addr/$host;
    /// the general variable engine is deferred. Unknown variable →
    /// None → fall back to weighted round-robin).
    fn hash_key_bytes(
        &self,
        key: &str,
        req: &crate::parse::request::ParsedRequest,
        remote: std::net::IpAddr,
    ) -> Option<Vec<u8>> {
        match key {
            "$uri" => Some(req.line.uri.clone()),
            "$request_uri" => {
                let mut v = req.line.uri.clone();
                if let Some(a) = &req.line.args {
                    v.push(b'?');
                    v.extend_from_slice(a);
                }
                Some(v)
            }
            "$remote_addr" => Some(match remote {
                std::net::IpAddr::V4(v) => v.octets().to_vec(),
                std::net::IpAddr::V6(v) => v.octets().to_vec(),
            }),
            "$host" => req.header("host").map(|h| h.to_vec()),
            _ => None,
        }
    }

    /// Algorithm-dispatch selection (mirrors the
    /// ngx_http_upstream_*_module method directives; health filtering
    /// shares peer_excluded; all excluded → None — the caller
    /// answers 502). Deviation: retries reselect with the same
    /// algorithm (ip_hash/hash stickiness → may reselect a failed
    /// peer, capped by the attempts budget).
    fn pick_peer(
        &mut self,
        idx: usize,
        hash_key: Option<&[u8]>,
        remote: Option<std::net::IpAddr>,
    ) -> Option<usize> {
        match self.config.upstreams[idx].algorithm.clone() {
            config::UpstreamAlgorithm::WeightedRoundRobin => self.rr_pick_live(idx),
            config::UpstreamAlgorithm::LeastConn => self.least_conn_pick(idx),
            config::UpstreamAlgorithm::IpHash => {
                let ip = remote?;
                let bytes = match ip {
                    std::net::IpAddr::V4(v) => v.octets().to_vec(),
                    std::net::IpAddr::V6(v) => v.octets().to_vec(),
                };
                self.pick_among(idx, Self::fnv1a(&bytes) as usize)
            }
            config::UpstreamAlgorithm::Hash { .. } => match hash_key {
                Some(k) => {
                    let h = Self::fnv1a(k) as usize;
                    self.pick_among(idx, h)
                }
                None => self.rr_pick_live(idx), // unknown variable → fallback
            },
            config::UpstreamAlgorithm::Random => {
                use std::sync::atomic::{AtomicU64, Ordering};
                static SEQ: AtomicU64 = AtomicU64::new(0);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                let mix = nanos
                    ^ SEQ
                        .fetch_add(1, Ordering::Relaxed)
                        .wrapping_mul(0x9E3779B97F4A7C15);
                self.pick_among(idx, mix as usize)
            }
        }
    }

    /// Modulo selection among live peers (shared by
    /// ip_hash/hash/random — mirrors each module's "hash value picks
    /// an index" semantics; deviation: modulo rather than a ketama
    /// ring).
    fn pick_among(&self, idx: usize, h: usize) -> Option<usize> {
        let servers = &self.config.upstreams[idx].servers;
        let health = &self.peer_health[idx];
        let avail: Vec<usize> = (0..servers.len())
            .filter(|&i| !peer_excluded(&health[i], &servers[i]))
            .collect();
        if avail.is_empty() {
            return None;
        }
        Some(avail[h % avail.len()])
    }

    /// least_conn selection (mirrors
    /// ngx_http_upstream_least_conn_module: fewest connections
    /// relative to weight — cross-multiplied comparison
    /// conns*weight; connection counts come from a live slab scan
    /// (versus peer->conns exact counting — deviation: O(slab) per
    /// selection; no counter-leak risk — client-abort paths stay
    /// accurate too).
    fn least_conn_pick(&mut self, idx: usize) -> Option<usize> {
        let counts: Vec<usize> = {
            let servers = &self.config.upstreams[idx].servers;
            (0..servers.len())
                .map(|si| {
                    self.slab.count_if(|t| match t {
                        Task::Conn(c) => {
                            matches!(
                                c.state,
                                ConnState::ProxyConnecting
                                    | ConnState::ProxySending
                                    | ConnState::ProxyReceiving
                                    | ConnState::ProxyStreaming
                            ) && c.proxy.as_ref().is_some_and(|s| {
                                s.meta.upstream_idx == Some(idx) && s.meta.server_idx == Some(si)
                            })
                        }
                        _ => false,
                    })
                })
                .collect()
        };
        let servers = &self.config.upstreams[idx].servers;
        let health = &self.peer_health[idx];
        let avail: Vec<usize> = (0..servers.len())
            .filter(|&i| !peer_excluded(&health[i], &servers[i]))
            .collect();
        if avail.is_empty() {
            return None;
        }
        // minimal conns/weight (cross-multiplying avoids floats; ties take the earlier)
        let mut best = avail[0];
        for &i in &avail[1..] {
            let (bc, bw) = (counts[best], servers[best].weight.max(1) as usize);
            let (ic, iw) = (counts[i], servers[i].weight.max(1) as usize);
            if ic * bw < bc * iw {
                best = i;
            }
        }
        Some(best)
    }

    /// Phase-engine advance (mirrors ngx_http_core_run_phases):
    /// PreAccess → Access → Content in order; the first non-Next
    /// result terminates (mirrors NGX_DECLINED being the only
    /// continue-to-next-phase signal); all Next → Next (no content
    /// module matched — a consequence of registry add/remove).
    fn run_phases(&self, ctx: &PhaseCtx<'_>) -> PhaseOutcome {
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
    fn run_log_phase(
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
    fn validate_request(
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
    fn apply_error_page(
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
    fn parse_error_response(&self, e: &RequestError) -> HttpResponse {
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

/// Content-Length numeric extraction (called after validate passes:
/// numeric format is guaranteed).
fn content_length_of(req: &ParsedRequest) -> Option<u64> {
    req.header("content-length")
        .and_then(|cl| std::str::from_utf8(cl).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// keepalive decision (mirrors nginx: an explicit Connection header
/// value wins; otherwise 1.1 defaults to keep-alive, 1.0/0.9 to
/// close). The token scan is zero-allocation ASCII case-insensitive
/// (equivalent to the lowercase-then-contains check for header tokens).
fn decide_keep_alive(req: &ParsedRequest) -> bool {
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

/// Case-insensitive ASCII substring search (zero-allocation — cf.
/// the nginx case-insensitive token checks; replaces the
/// lowercase-then-contains pattern on request paths).
fn ci_contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// UTF-8 view of raw request bytes: valid input borrows zero-copy;
/// invalid input falls back to the lossy conversion (same product as
/// `String::from_utf8_lossy` for malformed bytes).
fn utf8_view(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
    }
}

// ---- helpers ----

/// TLS certificate/key material loading (mirrors ngx_http_ssl_module's
/// certificate/key handling; PEM).
fn load_tls_material(
    cert_path: &Path,
    key_path: &Path,
) -> io::Result<(
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
)> {
    let cert_pem = std::fs::read(cert_path)?;
    let key_pem = std::fs::read(key_path)?;
    let mut cert_input = cert_pem.as_slice();
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_input)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no certificates in PEM",
        ));
    }
    let mut key_input = key_pem.as_slice();
    let key = rustls_pemfile::private_key(&mut key_input)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no private key in PEM"))?;
    Ok((certs, key))
}

/// SNI multi-certificate resolver (mirrors ngx_http_ssl_module's
/// server_name → certificate selection + default fallback).
/// Matching rules (deviation note: nginx also has regex server_name
/// and longest-suffix preference — this project supports exact
/// matches and leading wildcards `*.name`):
/// 1. exact match (case-insensitive) first
/// 2. wildcard `*.suffix` next
/// 3. no SNI / no hit → fallback (the first ssl server without
///    server_name, otherwise the first entry — mirrors the
///    default_server semantics)
#[derive(Debug)]
struct SniEntry {
    /// Non-regex name list (exact/wildcard matching —
    /// match_wildcard_names)
    plain: Vec<String>,
    /// Regex server_names (`~pat`; scanned in declaration order —
    /// mirrors ngx_http_core_server_name's regex semantics)
    regexes: Vec<config::CompiledRegex>,
    ck: Arc<rustls::sign::CertifiedKey>,
}

#[derive(Debug)]
struct SniResolver {
    entries: Vec<SniEntry>,
    fallback: Arc<rustls::sign::CertifiedKey>,
}

impl rustls::server::ResolvesServerCert for SniResolver {
    fn resolve(
        &self,
        client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        // ClientHello::server_name already normalized to the DNS lowercase name (IP form → None)
        let sni: Option<String> = client_hello.server_name().map(|n| n.to_lowercase());
        if let Some(name) = sni.as_deref().filter(|n| !n.is_empty()) {
            // exact/wildcard (longest suffix/prefix first — cf. the wc_head/wc_tail chain)
            if let Some(i) =
                config::match_wildcard_names(self.entries.iter().map(|e| e.plain.as_slice()), name)
            {
                return Some(self.entries[i].ck.clone());
            }
            // regex server_name (declaration order)
            for e in &self.entries {
                if e.regexes.iter().any(|re| re.is_match(name)) {
                    return Some(e.ck.clone());
                }
            }
        }
        Some(self.fallback.clone())
    }
}

/// SNI multi-certificate TLS config assembly (mirrors
/// ngx_http_ssl_module: iterate the ssl servers' certificate/key +
/// server_name lists). Called per listener with that listener's server
/// group (cf. ngx_http_ssl_servername's per-addr_conf certificate
/// lookup — the resolver knows only its own group's names). Failure
/// (file read / key mismatch) → Err (the caller degrades to plaintext
/// leniently — deviation kept).
fn build_sni_tls_config<'a>(
    servers: impl IntoIterator<Item = &'a ServerConfig>,
) -> io::Result<Arc<rustls::ServerConfig>> {
    let mut entries: Vec<SniEntry> = Vec::new();
    for s in servers {
        if !s.ssl {
            continue;
        }
        let (cert, key) = match (&s.ssl_certificate, &s.ssl_certificate_key) {
            (Some(c), Some(k)) => load_tls_material(c, k)?,
            _ => continue,
        };
        let signing = rustls::crypto::ring::sign::any_supported_type(&key)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // name-list split: non-regex (exact/wildcard) and regex (`~pat` compiled —
        // casing rules cf. server_name_regex)
        let mut plain = Vec::new();
        let mut regexes = Vec::new();
        for n in &s.server_name {
            if let Some(pat) = n.strip_prefix('~') {
                if let Some(re) = config::server_name_regex(pat) {
                    regexes.push(re);
                }
            } else {
                plain.push(n.clone());
            }
        }
        entries.push(SniEntry {
            plain,
            regexes,
            ck: Arc::new(rustls::sign::CertifiedKey::new(cert, signing)),
        });
    }
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no ssl certificate available",
        ));
    }
    // fallback: no-server_name entries preferred (cf. default_server), otherwise the first entry
    let fallback = entries
        .iter()
        .find(|e| e.plain.is_empty())
        .or(entries.first())
        .expect("非空")
        .ck
        .clone();
    #[allow(deprecated)]
    let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(SniResolver { entries, fallback }));
    // ALPN list (cf. the ngx_http_v2_module http2 directive: nginx serves
    // h2 + http/1.1 over TLS — an h2-only list rejects http/1.1-only
    // clients at the handshake ("peer doesn't support any known protocol"))
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Extract server_name from a ClientHello (SNI extension type 0 —
/// mirrors ngx_ssl_get_server_name's input source; minimal parser:
/// TLS record + handshake header + fixed-length field skipping +
/// extension scan. Truncated/malformed → None (SNI preference
/// absent — fall back to the listener default, mirroring the no-SNI
/// path).
fn parse_client_hello_sni(buf: &[u8]) -> Option<String> {
    // TLS record: ContentType(1)=0x16 handshake + version(2) + length(2)
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if buf.len() < 5 + rec_len {
        return None; // first read incomplete (ClientHello fragmented) → retry next time
    }
    // Handshake header: type(1)=1 ClientHello + length(3)
    if buf[5] != 1 {
        return None;
    }
    let hs_len = ((buf[6] as usize) << 16) | ((buf[7] as usize) << 8) | buf[8] as usize;
    if buf.len() < 9 + hs_len {
        return None;
    }
    let mut p = 9;
    // client_version(2) + random(32) (cf. the ClientHello structure —
    // ProtocolVersion is uint16)
    p += 2 + 32;
    // session_id (variable length)
    let sid_len = *buf.get(p)? as usize;
    p += 1 + sid_len;
    // cipher_suites (variable length)
    if p + 2 > buf.len() {
        return None;
    }
    let cs_len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2 + cs_len;
    // compression (variable length)
    let comp_len = *buf.get(p)? as usize;
    p += 1 + comp_len;
    // extensions
    if p + 2 > buf.len() {
        return None;
    }
    let ext_len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2;
    let ext_end = (p + ext_len).min(buf.len());
    while p + 4 <= ext_end {
        let etype = u16::from_be_bytes([buf[p], buf[p + 1]]);
        let elen = u16::from_be_bytes([buf[p + 2], buf[p + 3]]) as usize;
        p += 4;
        if p + elen > ext_end {
            return None;
        }
        if etype == 0 {
            // server_name list: len(2) + entries (type 0 host_name,
            // len 2, name) — q skips the list-length field
            let mut q = p + 2;
            let list_end = p + elen;
            while q + 3 <= list_end {
                let ntype = buf[q];
                let nlen = u16::from_be_bytes([buf[q + 1], buf[q + 2]]) as usize;
                q += 3;
                if q + nlen > list_end {
                    return None;
                }
                if ntype == 0 {
                    return String::from_utf8(buf[q..q + nlen].to_vec()).ok();
                }
                q += nlen;
            }
            return None;
        }
        p += elen;
    }
    None
}

fn peer_addr_of(fd: RawFd) -> io::Result<SocketAddr> {
    let mut storage: sockaddr_storage = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<sockaddr_storage>() as socklen_t;
    let r = unsafe {
        libc::getpeername(
            fd,
            &mut storage as *mut sockaddr_storage as *mut sockaddr,
            &mut len,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    from_sockaddr(&storage, len)
}

fn set_nodelay(fd: RawFd) {
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            &one as *const _ as *const _,
            mem::size_of::<libc::c_int>() as socklen_t,
        );
    }
}

/// Create a non-blocking, nodelay TCP socket (cf. ngx_event_connect_peer
/// 's nonblock + TCP_NODELAY settings). Returns -1 on any failure
/// (socket / fcntl) — the fd is closed before returning, so callers
/// never see a blocking fd that could stall the io_uring worker.
fn make_upstream_socket(domain: libc::c_int) -> libc::c_int {
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return -1;
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        unsafe {
            libc::close(fd);
        }
        return -1;
    }
    set_nodelay(fd);
    fd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AccessLogConfig, LocationConfig, LocationKind};
    use ngx_event::timer::{one_shot, timespec};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;

    // make_upstream_socket: the successful fd must be non-blocking; socket failure
    // returns -1 (the fcntl-failure path cannot be injected — the defensive branch is guaranteed by code review)
    #[test]
    fn make_upstream_socket_nonblock_or_minus_one() {
        let fd = make_upstream_socket(libc::AF_INET);
        assert!(fd >= 0);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0, "fd 应为非阻塞");
        unsafe {
            libc::close(fd);
        }
        // invalid protocol family → socket failure → -1 (no fd leak)
        assert_eq!(make_upstream_socket(9999), -1);
    }

    // policy gate for h2 DNS address-level failover (cf. the ngx_http_upstream_next
    // next_upstream class check): switching allowed only when the error class is on; off disables it.
    #[test]
    fn h2_failover_error_gate() {
        use crate::config::{NextUpstreamPolicy, FT_ERROR, FT_HTTP_502, FT_TIMEOUT};
        // default (error|timeout) → allowed
        assert!(HttpServer::h2_failover_error_allowed(
            &NextUpstreamPolicy::default()
        ));
        // off (flags 0) → forbidden
        assert!(!HttpServer::h2_failover_error_allowed(
            &NextUpstreamPolicy {
                flags: 0,
                tries: 0,
                timeout: std::time::Duration::ZERO,
            }
        ));
        // status classes only (no error bit) → forbidden (connect failure is not a status class)
        assert!(!HttpServer::h2_failover_error_allowed(
            &NextUpstreamPolicy {
                flags: FT_HTTP_502 | FT_TIMEOUT,
                tries: 0,
                timeout: std::time::Duration::ZERO,
            }
        ));
        // error only → allowed
        assert!(HttpServer::h2_failover_error_allowed(&NextUpstreamPolicy {
            flags: FT_ERROR,
            tries: 0,
            timeout: std::time::Duration::ZERO,
        }));
    }

    // Regression (demo /slow/ observation): the cached-connection budget
    // bump is gated on the error class only (cf. ngx_http_upstream_next:
    // `peer.cached && ft_type == NGX_HTTP_UPSTREAM_FT_ERROR → tries++`).
    // Single-server group (peer budget 1) holding a pooled connection:
    // FT_ERROR (stale-keepalive silent reconnect) gets one extra attempt;
    // FT_TIMEOUT does not — nginx's single-server free branch zeroes
    // tries and the bump never applies → no retry → 504 after one attempt.
    #[test]
    fn proxy_retry_cached_bump_error_class_only() {
        use crate::config::{FT_ERROR, FT_HTTP_502, FT_INVALID_HEADER, FT_TIMEOUT};
        let mk = |reused: bool| {
            let mut sess = ProxySession::dummy();
            sess.reused = reused;
            // single-server group: peer budget 1, first attempt consumed
            sess.meta.peer_tries = 1;
            sess.meta.attempts = 1;
            sess
        };
        // FT_ERROR on a reused connection: bump → budget 2 → retry allowed
        // (single-server cached-error: free zeroes tries, the bump restores 1)
        assert!(HttpServer::proxy_can_retry(&mk(true), FT_ERROR));
        // FT_TIMEOUT on a reused connection: no bump → budget 1 → no retry
        assert!(!HttpServer::proxy_can_retry(&mk(true), FT_TIMEOUT));
        // invalid-header class: no bump either
        assert!(!HttpServer::proxy_can_retry(&mk(true), FT_INVALID_HEADER));
        // fresh connection (not reused): no bump for any class
        assert!(!HttpServer::proxy_can_retry(&mk(false), FT_ERROR));
        assert!(!HttpServer::proxy_can_retry(&mk(false), FT_TIMEOUT));
        // multi-server group (peer budget 2): timeout retry is budgeted
        // normally (nginx counts down from N — the bump is irrelevant here)
        let mut multi = mk(true);
        multi.meta.peer_tries = 2;
        assert!(HttpServer::proxy_can_retry(&multi, FT_TIMEOUT));
        // status-class path (class 0 — never bumps): with the status flag
        // on, a single-server group still does not retry the status
        let mut sess = mk(true);
        sess.meta.retry.flags = FT_ERROR | FT_TIMEOUT | FT_HTTP_502;
        assert!(!HttpServer::proxy_status_retry_ok(&sess, 502));
        // same session, error class: the bump applies → retry allowed
        assert!(HttpServer::proxy_can_retry(&sess, FT_ERROR));
    }

    #[test]
    fn proxy_retry_cached_bump_multi_server_never() {
        // multi-server group: the cached bump never applies (cf.
        // proxy_cached_bump — the round-robin tried mask caps attempts at
        // N distinct servers), so the error-class budget is N like any
        // other class; a single-server group keeps the bump (stale
        // reconnect)
        use crate::config::{FT_ERROR, FT_TIMEOUT};
        let mk = |peer_tries: usize, attempts: u32, reused: bool| {
            let mut sess = ProxySession::dummy();
            sess.reused = reused;
            sess.meta.peer_tries = peer_tries;
            sess.meta.attempts = attempts;
            sess
        };
        // multi (peer budget 2), reused error class: first failure retries
        // (attempts 1 < budget 2 — no bump: the budget stays 2, not 3)
        assert!(HttpServer::proxy_can_retry(&mk(2, 1, true), FT_ERROR));
        // second failure: attempts == budget → no retry (the pre-fix bump
        // allowed a third attempt that wrapped onto an already-tried peer)
        assert!(!HttpServer::proxy_can_retry(&mk(2, 2, true), FT_ERROR));
        assert!(!HttpServer::proxy_can_retry(&mk(2, 2, true), FT_TIMEOUT));
        // single (peer budget 1), reused error class: the bump still applies
        // (budget 2 → the stale reconnect is allowed once)
        assert!(HttpServer::proxy_can_retry(&mk(1, 1, true), FT_ERROR));
        // the bump helper itself: error class + single-server + reused only
        assert_eq!(HttpServer::proxy_cached_bump(true, FT_ERROR, 1), 1);
        assert_eq!(HttpServer::proxy_cached_bump(true, FT_ERROR, 2), 0);
        assert_eq!(HttpServer::proxy_cached_bump(true, FT_TIMEOUT, 1), 0);
        assert_eq!(HttpServer::proxy_cached_bump(false, FT_ERROR, 1), 0);
    }

    // regression test (review P2 — h2 DNS failover fd double-close):
    // close_fd must reset fd to -1 after closing and be idempotent —
    // otherwise Drop would close a released (possibly reused) fd number twice.
    // Closure is probed through the socketpair peer (EOF on a MSG_DONTWAIT
    // recv) instead of a bare-number fcntl assertion: under the parallel
    // suite another test can re-open the just-released number inside the
    // check window, and the bare-number probe then observes a live fd
    // (cf. the h2_dead_stream hardening — the peer-side observation cannot
    // be fooled by number reuse).
    #[test]
    fn proxy_session_close_fd_idempotent_no_double_close() {
        let mut sv = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        let mut sess = ProxySession::dummy();
        sess.fd = sv[0];

        sess.close_fd();
        assert_eq!(sess.fd, -1, "close_fd 后 fd 必须复位为 -1");
        let mut probe = [0u8; 1];
        assert_eq!(
            unsafe {
                libc::recv(
                    sv[1],
                    probe.as_mut_ptr() as *mut libc::c_void,
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            0,
            "对端应观察到 EOF——会话 fd 已关闭"
        );

        // simulate fd-number reuse: after a new open takes back the just-released
        // number, close_fd again (fd already -1) must be a no-op, never closing the new fd
        // (the new fd is owned by this test — its validity check is reuse-proof)
        use std::os::unix::io::AsRawFd;
        let reuse = std::fs::File::open("/dev/null").expect("open /dev/null");
        let reuse_fd = reuse.as_raw_fd();
        sess.close_fd();
        assert!(
            unsafe { libc::fcntl(reuse_fd, libc::F_GETFD) } >= 0,
            "二次 close_fd 不得关闭复用了同一编号的新 fd"
        );
        unsafe { libc::close(sv[1]) };
    }

    // same invariant on the Drop path: a session carrying a real fd has it
    // closed after drop, and the internal reset guarantees no double close
    // (peer-EOF probe — cf. the idempotency test's race-proof pattern).
    #[test]
    fn proxy_session_drop_closes_fd_once() {
        let mut sv = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        {
            let mut sess = ProxySession::dummy();
            sess.fd = sv[0];
            assert_eq!(sess.fd, sv[0]);
        } // drop → close_fd
        let mut probe = [0u8; 1];
        assert_eq!(
            unsafe {
                libc::recv(
                    sv[1],
                    probe.as_mut_ptr() as *mut libc::c_void,
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            0,
            "drop 后对端应观察到 EOF"
        );
        unsafe { libc::close(sv[1]) };
    }

    // Regression (worker SIGSEGV / heap corruption): tearing down an
    // upstream session while its Read SQE is still armed must wake the
    // read (shutdown before close). Otherwise the kernel keeps the
    // blocked read alive on the orphaned socket file and — when the
    // backend finally responds (e.g. ~3s after a proxy_read_timeout 504
    // teardown) — copies the response into read_buf, which the HttpConn
    // has already freed → heap corruption → SIGSEGV in a later malloc
    // (observed via the example smoke suite: "worker failed
    // (status 0xb), not respawning"). Bounded heartbeat wait: without
    // the shutdown-wakeup the armed read never completes (peer stays
    // open, no data) and the loop times out.
    #[test]
    fn proxy_session_close_fd_wakes_armed_read() {
        let mut sv = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        let (a, b) = (sv[0], sv[1]);

        let mut ring = EventLoop::new().unwrap();
        let mut buf = [0u8; 16];
        // arm the read on `a` and issue it (the in-flight state at teardown)
        let sqe = opcode::Read::new(Fd(a), buf.as_mut_ptr(), buf.len() as u32)
            .build()
            .user_data(1);
        unsafe { ring.push(sqe) };
        ring.flush().unwrap();

        // teardown: close_fd must wake the armed read before closing
        let mut sess = ProxySession::dummy();
        sess.fd = a;
        sess.close_fd();

        let start = std::time::Instant::now();
        // one_shot holds a *const Timespec until processing — heap-box the
        // timespecs so their addresses stay stable across loop iterations
        let mut heartbeats: Vec<Box<Timespec>> = Vec::new();
        let mut read_res: Option<i32> = None;
        while read_res.is_none() && start.elapsed() < Duration::from_secs(3) {
            let hb = Box::new(timespec(Duration::from_millis(150)));
            unsafe { ring.push(one_shot(hb.as_ref(), 2)) };
            heartbeats.push(hb);
            for (res, ud) in ring.poll(1).unwrap() {
                if ud == 1 {
                    read_res = Some(res);
                }
            }
        }
        unsafe { libc::close(b) };
        assert!(
            read_res.is_some(),
            "close_fd 必须先 shutdown 唤醒在途 read——否则 read 阻塞至对端写入（延迟拷贝 UAF 根因）"
        );
        assert!(
            read_res.unwrap() <= 0,
            "唤醒后的 read 应以无数据完成（res <= 0），实际 {}",
            read_res.unwrap()
        );
    }

    // Regression (demo suite ka2 silent-502 observation): a failed h2
    // stream never returns its upstream connection to the keepalive
    // pool. A read-timeout failure leaves the backend mid-response (e.g.
    // /slow/ still sleeping); pooling that fd hands the backend's late
    // response to the next reuser as a corrupt response start — the
    // parse fails with invalid-header, which is outside the configured
    // retry classes, so the client sees a silent 502. The dead stream's
    // fd must be closed instead (cf. ngx_http_upstream_keepalive_module:
    // only a cleanly completed upstream exchange is cached).
    #[test]
    fn h2_dead_stream_never_pools_upstream_fd() {
        let cfg = proxy_config(None, vec![]);
        let mut server = HttpServer::bind(cfg.clone()).unwrap();

        // two socketpairs: the dead stream's fd (pair 1) and the live
        // stream's fd (pair 2) — closure is probed through the pair end
        // (shutdown/close → EOF on the peer); an fcntl check on the bare
        // number would race with fd-number reuse by parallel tests
        let mut sv1 = [0 as libc::c_int; 2];
        let mut sv2 = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv1.as_mut_ptr(),
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv2.as_mut_ptr(),
                )
            },
            0
        );
        let (dead_fd, dead_peer) = (sv1[0], sv1[1]);
        let (live_fd, live_peer) = (sv2[0], sv2[1]);

        // Minimal stream task state for finalization: the dummy session's
        // defaults already match the timeout scenario (headers never
        // received → no Connection: close visible; body_expect None →
        // framing considered complete).
        let mk_stream = |dead: bool, fd: RawFd| H2UpstreamStream {
            shared: Arc::new(Mutex::new(H2Shared::new())),
            stream_id: 1,
            req: ParsedRequest {
                line: RequestLine {
                    method: Method::Get,
                    uri: b"/api/x".to_vec(),
                    args: None,
                    version: HttpVersion { major: 2, minor: 0 },
                    uri_flags: UriFlags::default(),
                },
                headers: vec![],
            },
            backend: H2Up::Proxy({
                let mut sess = ProxySession::dummy();
                sess.fd = fd;
                sess.pool_key = Some(("127.0.0.1".to_string(), 18082u16, 8usize));
                sess
            }),
            dns_candidates: Vec::new(),
            retry: Default::default(),
            op: H2Op::ClientWrite,
            hdr_sent: false,
            dead,
            dead_status: 504,
            final_status: 200,
            final_headers: Vec::new(),
            end_stream_sent: false,
            out_pending: Vec::new(),
            write_off: 0,
            relay_hold: Vec::new(),
            read_buf: Arc::from(vec![0u8; 16].into_boxed_slice()),
            registry: ModuleRegistry::new(Vec::new()),
            config: cfg.clone(),
        };

        // dead stream (read-timeout failure): the upstream fd must be
        // closed and must NOT enter the keepalive pool
        server.h2_stream_complete(mk_stream(true, dead_fd));
        assert!(
            server.upstream_pool.is_empty(),
            "失败流的 upstream fd 不得进入 keepalive 池（否则后端延迟响应会污染池连接 → 静默 502）"
        );
        // closed-fd probe through the socketpair peer: shutdown/close →
        // EOF (0); a non-blocking read cannot hang on the regression path
        // (peer still open, no data → EAGAIN)
        let mut probe = [0u8; 1];
        let pr = unsafe {
            libc::recv(
                dead_peer,
                probe.as_mut_ptr() as *mut libc::c_void,
                1,
                libc::MSG_DONTWAIT,
            )
        };
        assert_eq!(
            pr, 0,
            "失败流的 upstream fd 必须已关闭（对端应见 EOF，EAGAIN=仍打开）"
        );

        // positive control — a cleanly completed stream still pools its
        // fd (the pool path itself keeps working)
        server.h2_stream_complete(mk_stream(false, live_fd));
        let pooled = server
            .upstream_pool
            .get(&("127.0.0.1".to_string(), 18082u16))
            .cloned()
            .unwrap_or_default();
        assert_eq!(pooled, vec![live_fd], "正常完成的流应回池复用");

        unsafe {
            libc::close(live_fd);
            libc::close(dead_peer);
            libc::close(live_peer);
        }
    }

    /// Test root directory (unique per-test name to avoid
    /// interference between parallel tests).
    fn test_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ioring-http-test-{}", name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.html"), b"<h1>index</h1>").unwrap();
        fs::write(dir.join("hello.txt"), b"hello world").unwrap();
        dir
    }

    fn test_config(root: &Path) -> Arc<HttpConfig> {
        test_config_with_log(root, None)
    }

    fn test_config_with_log(root: &Path, access_log: Option<AccessLogConfig>) -> Arc<HttpConfig> {
        test_config_full(root, access_log, false, false)
    }

    fn test_config_full(
        root: &Path,
        access_log: Option<AccessLogConfig>,
        etag: bool,
        autoindex: bool,
    ) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag,
                autoindex,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    /// Start the server thread; returns (join handle, stop handle,
    /// listen address).
    fn spawn(root: &Path) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
        spawn_config(test_config(root))
    }

    fn spawn_config(
        config: Arc<HttpConfig>,
    ) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
        let mut server = HttpServer::bind(config).unwrap();
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });
        (jh, handle, addr)
    }

    fn connect(addr: SocketAddr) -> TcpStream {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_nodelay(true).unwrap();
        s
    }

    /// Spawn on a pre-bound listener (shared-listener scenario — several
    /// servers declare the listener's actual address, forming one
    /// listener group; cf. the nginx per-addr_conf virtual-server set).
    fn spawn_with_listener(
        config: Arc<HttpConfig>,
        listener: Listener,
    ) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
        let addr = listener.addr;
        let mut server = HttpServer::with_listener(config, listener).unwrap();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });
        (jh, handle, addr)
    }

    struct Resp {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Resp {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// Read status line + headers (HEAD response scenario:
    /// Content-Length present but no body).
    fn read_head(r: &mut BufReader<TcpStream>) -> (u16, Vec<(String, String)>) {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .unwrap_or_else(|| panic!("状态行解析失败: {:?}", line))
            .parse()
            .unwrap();

        let mut headers = Vec::new();
        loop {
            line.clear();
            let n = r.read_line(&mut line).unwrap();
            assert!(n > 0, "头部读取遇 EOF");
            let l = line.trim_end_matches(['\r', '\n']);
            if l.is_empty() {
                break;
            }
            if let Some((n, v)) = l.split_once(':') {
                headers.push((n.trim().to_string(), v.trim().to_string()));
            }
        }
        (status, headers)
    }

    /// Read a full HTTP message (status line + headers +
    /// Content-Length body).
    fn read_message(r: &mut BufReader<TcpStream>) -> Resp {
        let (status, headers) = read_head(r);
        // chunked response decoding (cf. the streaming proxy client framing)
        let chunked = headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
        let body = if chunked {
            read_chunked_body(r)
        } else {
            let cl: usize = headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.parse().unwrap())
                .unwrap_or(0);
            let mut body = vec![0u8; cl];
            if cl > 0 {
                r.read_exact(&mut body).unwrap();
            }
            body
        };
        Resp {
            status,
            headers,
            body,
        }
    }

    /// chunked body reading (test-side decoding: size line, data,
    /// and CRLF up to the terminating chunk).
    fn read_chunked_body(r: &mut BufReader<TcpStream>) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut line = String::new();
            let n = r.read_line(&mut line).unwrap();
            assert!(n > 0, "chunked 读取遇 EOF");
            let size = usize::from_str_radix(line.trim(), 16).unwrap();
            if size == 0 {
                // terminating chunk (the trailer section reads to the blank line)
                loop {
                    let mut t = String::new();
                    let n = r.read_line(&mut t).unwrap();
                    assert!(n > 0);
                    if t.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            let mut data = vec![0u8; size + 2]; // +CRLF
            r.read_exact(&mut data).unwrap();
            out.extend_from_slice(&data[..size]);
        }
        out
    }

    /// Read until EOF (HTTP/0.9 and Connection: close scenarios).
    fn read_to_eof(mut r: BufReader<TcpStream>) -> Vec<u8> {
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn get_200_file_and_index() {
        let root = test_root("get200");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        assert_eq!(resp.header("Content-Type"), Some("text/plain"));
        assert_eq!(resp.header("Content-Length"), Some("11"));
        assert!(resp.header("Server").is_some());
        assert!(resp.header("Date").is_some());

        // directory → index.html
        s.write_all(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"<h1>index</h1>");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn get_404_missing() {
        let root = test_root("get404");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"GET /nope.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 404);
        assert!(String::from_utf8_lossy(&resp.body).contains("404 Not Found"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn head_empty_body_with_length() {
        let root = test_root("head");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"HEAD /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        // HEAD: reading the status line + headers completes (Content-Length declares the size but no body bytes)
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 200);
        let cl = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.as_str());
        assert_eq!(cl, Some("11"), "Content-Length = 原始文件大小");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn post_405() {
        let root = test_root("post405");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 405);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_method_400() {
        let root = test_root("inv400");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"BADDOWN / HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 400);
        assert_eq!(resp.header("Connection"), Some("close"), "400 强制关闭");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keepalive_sequential_requests() {
        let root = test_root("keepalive");
        let (jh, handle, addr) = spawn(&root);

        // two sequential requests on one connection (1.1 default keep-alive)
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        s.write_all(b"GET /index.html HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"<h1>index</h1>");
        assert_eq!(resp.header("Connection"), Some("keep-alive"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// keepalive_timeout idle enforcement (mirrors
    /// ngx_http_keepalive's idle timer): idle timeout after the
    /// response → the server closes the connection (the client reads
    /// EOF).
    #[test]
    fn keepalive_idle_timeout_closes() {
        let root = test_root("ka_timeout");
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: Some(Duration::from_secs(1)),
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // keep-alive request → response normal
        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        // idle > 1s → server closes (EOF — cf. ngx_close_connection)
        let mut extra = [0u8; 1];
        assert_eq!(s.read(&mut extra).unwrap(), 0, "空闲超时后服务端应关闭连接");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// keepalive_timeout 0 → keepalive disabled (mirrors nginx: the
    /// header filter sends Connection: close and the connection is
    /// not reused after the response).
    #[test]
    fn keepalive_timeout_zero_disables_keepalive() {
        let root = test_root("ka_zero");
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: Some(Duration::ZERO),
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: Some(Duration::ZERO),
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Connection"), Some("close"), "0 → 强制关闭");

        // connection closed after the response (EOF) — the second sequential request cannot reuse it
        let mut extra = [0u8; 1];
        assert_eq!(s.read(&mut extra).unwrap(), 0, "0 → 响应后关闭连接");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Config with a server-level `client_header_timeout` (everything
    /// else mirrors [`test_config`]).
    fn test_config_ch(root: &Path, ch: Option<Duration>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: ch,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    /// client_header_timeout — pre-first-request wait (no bytes ever
    /// sent): the window expiry closes the connection silently, no
    /// response (cf. ngx_http_wait_request_handler's timedout path →
    /// ngx_http_close_connection).
    #[test]
    fn client_header_timeout_pre_request_closes() {
        let root = test_root("ch_pre");
        let config = test_config_ch(&root, Some(Duration::from_secs(1)));
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        let mut buf = [0u8; 1];
        assert_eq!(
            s.read(&mut buf).unwrap(),
            0,
            "首请求停滞超时应静默关闭连接（无响应字节）"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// client_header_timeout — partial request line (no CRLF yet): the
    /// window expiry answers 408 then closes (cf.
    /// ngx_http_process_request_line's timedout path →
    /// ngx_http_close_request(r, NGX_HTTP_REQUEST_TIME_OUT)).
    #[test]
    fn client_header_timeout_partial_request_sends_408() {
        let root = test_root("ch_408");
        let config = test_config_ch(&root, Some(Duration::from_secs(1)));
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // partial request line → the parser waits for more bytes
        s.write_all(b"GET / HTT").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 408, "请求行停滞超时应回 408");
        // 408 → Connection: close semantics: the conn closes after the response
        let mut extra = [0u8; 1];
        assert_eq!(s.read(&mut extra).unwrap(), 0, "408 后应关闭连接");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// client_header_timeout — request line complete, headers
    /// incomplete (no terminating empty line): 408 (cf.
    /// ngx_http_process_request_header's timedout path).
    #[test]
    fn client_header_timeout_partial_headers_sends_408() {
        let root = test_root("ch_408_hdr");
        let config = test_config_ch(&root, Some(Duration::from_secs(1)));
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 408, "头部停滞超时应回 408");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// client_header_timeout — subsequent request on a keepalive conn:
    /// the window cleared at the first request's completion; the new
    /// cycle re-arms fresh at its first partial read (cf.
    /// ngx_http_set_keepalive removing the keepalive timer +
    /// ngx_http_read_request_header re-arming client_header_timeout).
    #[test]
    fn client_header_timeout_second_request_sends_408() {
        let root = test_root("ch_second");
        let config = test_config_ch(&root, Some(Duration::from_secs(1)));
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // first request → 200 (the window cleared at its completion)
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);
        // second request partial → fresh window → expiry → 408
        s.write_all(b"GET / HTT").unwrap();
        assert_eq!(
            read_message(&mut r).status,
            408,
            "后续请求行停滞超时应回 408"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// client_header_timeout — h2 pre-first-request stall (preface
    /// sent, no request frame ever): the window expiry sends
    /// GOAWAY(PROTOCOL_ERROR) then closes (cf. ngx_http_v2_read_handler's
    /// timedout path → ngx_http_finalize_connection(NGX_HTTP_V2_PROTOCOL_ERROR)).
    #[test]
    fn client_header_timeout_h2_preface_stall_goes_away() {
        let root = test_root("ch_h2");
        let config = test_config_ch(&root, Some(Duration::from_secs(1)));
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // h2c prior-knowledge preface → the conn enters h2 mode (the
        // server answers with its SETTINGS); then stall (no request)
        s.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").unwrap();

        // read frames until a GOAWAY shows up (SETTINGS first)
        let mut buf = Vec::new();
        let mut tmp = [0u8; 256];
        let mut goaway_code: Option<u32> = None;
        while goaway_code.is_none() {
            let n = s.read(&mut tmp).unwrap();
            assert!(n > 0, "h2 停滞应触发 GOAWAY 而非静默关闭");
            buf.extend_from_slice(&tmp[..n]);
            // scan the frame sequence: 9-byte header + payload
            let mut off = 0;
            while off + 9 <= buf.len() {
                let len = ((buf[off] as usize) << 16)
                    | ((buf[off + 1] as usize) << 8)
                    | (buf[off + 2] as usize);
                let ftype = buf[off + 3];
                if off + 9 + len > buf.len() {
                    break;
                }
                if ftype == 0x07 && len >= 8 {
                    goaway_code = Some(u32::from_be_bytes([
                        buf[off + 13],
                        buf[off + 14],
                        buf[off + 15],
                        buf[off + 16],
                    ]));
                    break;
                }
                off += 9 + len;
            }
        }
        assert_eq!(goaway_code, Some(0x1), "GOAWAY 错误码应为 PROTOCOL_ERROR");
        // after the GOAWAY the conn closes (EOF)
        let mut extra = [0u8; 1];
        assert_eq!(s.read(&mut extra).unwrap(), 0, "GOAWAY 后应关闭连接");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// client_header_timeout — the window ends at request-header
    /// completion: the body phase is no longer gated by it (nginx's
    /// client_body_timeout is a separate directive, not implemented
    /// here — the body wait stays unbounded as before).
    #[test]
    fn client_header_timeout_body_phase_not_gated() {
        let root = test_root("ch_body");
        let config = test_config_ch(&root, Some(Duration::from_secs(1)));
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // headers complete (CL: 5) → the window cleared at Done
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\n")
            .unwrap();
        // body arrives well beyond the 1s window → the request still completes
        std::thread::sleep(Duration::from_millis(1500));
        s.write_all(b"12345").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(
            read_message(&mut r).status,
            200,
            "body 阶段不应受头部窗口约束"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- DeadlineTable unit tests (heartbeat-driven timeout machinery —
    // the pure-logic core behind the keepalive/proxy deadline arms) ----

    #[test]
    fn deadline_table_arm_then_expire() {
        let mut t = DeadlineTable::new();
        assert!(t.is_empty());
        // zero duration → expired at any subsequent now
        t.arm(7, Duration::ZERO, DeadlineKind::KaIdle);
        assert!(!t.is_empty());
        let expired = t.take_expired(Instant::now());
        assert_eq!(expired, vec![(7, DeadlineKind::KaIdle)]);
        assert!(t.is_empty());
        // a far-future deadline does not expire yet
        t.arm(8, Duration::from_secs(60), DeadlineKind::ProxyRead);
        assert!(t.take_expired(Instant::now()).is_empty());
    }

    #[test]
    fn h2_idle_predicate_matrix() {
        let addr: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mk = |ka: Duration, idle: Option<Instant>| -> (HttpConn, Arc<Mutex<H2Shared>>) {
            let sh = Arc::new(Mutex::new(H2Shared::new()));
            sh.lock().unwrap().idle_since = idle;
            let mut c = HttpConn::new(-1, addr);
            c.h2 = Some(H2Conn::new());
            c.h2_shared = Some(sh.clone());
            c.ka_timeout = ka;
            (c, sh)
        };
        // idle beyond the keepalive window → reap (non-draining)
        let (c, _sh) = mk(Duration::ZERO, Some(Instant::now()));
        assert!(
            HttpServer::h2_idle_for_close(&c, false),
            "空闲超过 keepalive 窗口应回收"
        );
        // idle within the window → keep
        let (c, _sh) = mk(Duration::from_secs(3600), Some(Instant::now()));
        assert!(
            !HttpServer::h2_idle_for_close(&c, false),
            "窗口内空闲不应回收"
        );
        // draining → close regardless of the window
        let (c, _sh) = mk(Duration::from_secs(3600), Some(Instant::now()));
        assert!(
            HttpServer::h2_idle_for_close(&c, true),
            "排干应关闭空闲 h2 连接"
        );
        // pre-first-request conn (no shared): drain-only
        let mut c = HttpConn::new(-1, addr);
        c.h2 = Some(H2Conn::new());
        assert!(
            !HttpServer::h2_idle_for_close(&c, false),
            "首请求前连接非排干不回收"
        );
        assert!(
            HttpServer::h2_idle_for_close(&c, true),
            "首请求前连接排干应关闭"
        );
        // active stream → never (even while draining)
        let (c, sh) = mk(Duration::ZERO, Some(Instant::now()));
        {
            let mut s = sh.lock().unwrap();
            s.busy = true;
            s.active = 3;
        }
        assert!(
            !HttpServer::h2_idle_for_close(&c, true),
            "活动流连接不得关闭"
        );
        // queued output frames → never
        let (c, sh) = mk(Duration::ZERO, Some(Instant::now()));
        sh.lock().unwrap().pending_frames = vec![0];
        assert!(
            !HttpServer::h2_idle_for_close(&c, false),
            "待发光帧连接不得关闭"
        );
        // static-path conn (ka_idle) → excluded (the KaIdle deadline reaps it)
        let (mut c, _sh) = mk(Duration::ZERO, Some(Instant::now()));
        c.ka_idle = true;
        assert!(
            !HttpServer::h2_idle_for_close(&c, false),
            "静态路径 h2 连接由 KaIdle 回收"
        );
        // pending write output / no h2 → false
        let (mut c, _sh) = mk(Duration::ZERO, Some(Instant::now()));
        c.write_buf = vec![0];
        assert!(
            !HttpServer::h2_idle_for_close(&c, false),
            "有写出缓冲不得关闭"
        );
        c.write_buf.clear();
        c.h2 = None;
        assert!(
            !HttpServer::h2_idle_for_close(&c, false),
            "非 h2 连接不适用"
        );
    }

    #[test]
    fn deadline_table_rearm_replaces_entry() {
        let mut t = DeadlineTable::new();
        // cf. ngx_add_timer re-arm semantics: the previous entry is replaced,
        // not accumulated (the bounded-table invariant)
        t.arm(3, Duration::ZERO, DeadlineKind::KaIdle);
        t.arm(3, Duration::from_secs(60), DeadlineKind::ProxySend);
        // past both windows only the re-armed deadline exists — an
        // accumulating scheme would also surface the zero-duration one
        assert_eq!(
            t.take_expired(Instant::now() + Duration::from_secs(120)),
            vec![(3, DeadlineKind::ProxySend)]
        );
        assert!(t.is_empty());
    }

    #[test]
    fn deadline_table_purge_drops_entry() {
        let mut t = DeadlineTable::new();
        t.arm(5, Duration::ZERO, DeadlineKind::ProxyConnect);
        // cf. ngx_del_timer at task teardown: a purged cookie never fires
        t.purge(5);
        assert!(t.take_expired(Instant::now()).is_empty());
        assert!(t.is_empty());
    }

    #[test]
    fn deadline_table_sweep_dead_drops_gone_cookies() {
        let mut t = DeadlineTable::new();
        t.arm(1, Duration::from_secs(60), DeadlineKind::KaIdle);
        t.arm(2, Duration::from_secs(60), DeadlineKind::H2Read);
        // bulk-removal path (close_idle_connections): keep only cookie 1
        t.sweep_dead(|c| c == 1);
        // past both windows: only the kept cookie expires (cookie 2 was swept)
        assert_eq!(
            t.take_expired(Instant::now() + Duration::from_secs(120)),
            vec![(1, DeadlineKind::KaIdle)]
        );
        assert!(t.is_empty());
    }

    #[test]
    fn connection_close_header_closes() {
        let root = test_root("closehdr");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Connection"), Some("close"));

        // the server should close the connection: subsequent reads get EOF
        drop(r);
        let mut extra = [0u8; 1];
        assert_eq!(s.read(&mut extra).unwrap(), 0, "响应后应 EOF");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn http11_missing_host_400() {
        let root = test_root("nohost");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        // 1.1 request without a Host header
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nAccept: */*\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 400);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn http09_body_only() {
        let root = test_root("http09");
        let (jh, handle, addr) = spawn(&root);

        // HTTP/0.9: no version string, no headers; the response is body only, then close
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt\r\n").unwrap();
        let r = BufReader::new(s);
        let body = read_to_eof(r);
        assert_eq!(body, b"hello world");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dotdot_traversal_400() {
        let root = test_root("traversal");
        let (jh, handle, addr) = spawn(&root);

        // %2e%2e decodes to ".." and crosses the root → DotDotOverflow → 400
        let mut s = connect(addr);
        s.write_all(b"GET /%2e%2e/%2e%2e/etc/passwd HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 400);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn http2_version_505() {
        let root = test_root("ver505");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"GET / HTTP/2.0\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 505);
        assert_eq!(resp.header("Connection"), Some("close"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn post_with_content_length_405() {
        let root = test_root("clpos");
        let (jh, handle, addr) = spawn(&root);

        // CL>0 body discard supported; POST → 405 (method validation, cf.
        // the static module POST rejection; CL validation passes first — status-code order)
        let mut s = connect(addr);
        s.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 405);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chunked_te_accepted_invalid_te_501() {
        // TE: chunked passed (received in the body phase); static + POST →
        // method-validation 405 (cf. semantic validation preceding handler dispatch). Illegal TE still 501.
        let root = test_root("chunked");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 405);

        // illegal TE (non-chunked) → 501 (TE validation precedes the method decision)
        let mut s2 = connect(addr);
        s2.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: gzip\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        assert_eq!(read_message(&mut r2).status, 501);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn split_request_across_writes() {
        // request across multiple TCP fragments (incremental parse pipeline end-to-end check)
        let root = test_root("split");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"GET /hel").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        s.write_all(b"lo.txt HT").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        s.write_all(b"TP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn many_sequential_connections() {
        // multi-connection rotation: slab slot reuse and generation invalidation end-to-end check
        let root = test_root("multiconn");
        let (jh, handle, addr) = spawn(&root);
        for i in 0..10 {
            let mut s = connect(addr);
            s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let resp = read_message(&mut r);
            assert_eq!(resp.status, 200, "conn {}", i);
            drop(r);
            drop(s); // trigger the peer-close path (res==0)
        }
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn access_log_combined_lines() {
        let root = test_root("accesslog");
        let log_path = root.join("access.log");
        let config = test_config_with_log(
            &root,
            Some(AccessLogConfig {
                path: log_path.clone(),
                format: "combined".to_string(),
            }),
        );
        let mut server = HttpServer::bind(config).unwrap();
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });

        // two requests (200 + 404), with referer/UA
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nReferer: http://ref.example/\r\nUser-Agent: test-agent/1.0\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        let mut s2 = connect(addr);
        s2.write_all(b"GET /nope.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        assert_eq!(read_message(&mut r2).status, 404);

        handle.stop();
        jh.join().unwrap(); // flush_log before run() exits

        let content = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "日志行数: {:?}", lines);

        // first line: 200 + referer/UA + body_bytes=11
        let l0 = lines[0];
        assert!(l0.contains(r#""GET /hello.txt HTTP/1.1" 200 11"#), "{}", l0);
        assert!(l0.contains(r#""http://ref.example/""#), "{}", l0);
        assert!(l0.contains(r#""test-agent/1.0""#), "{}", l0);
        assert!(l0.starts_with("127.0.0.1 - - ["), "{}", l0);

        // second line: 404 + missing headers → "-"
        let l1 = lines[1];
        assert!(l1.contains(r#""GET /nope.txt HTTP/1.1" 404"#), "{}", l1);
        assert!(l1.contains(r#""-" "-""#), "{}", l1);

        let _ = fs::remove_dir_all(&root);
    }

    /// log_format custom format (mirrors ngx_http_log_module:
    /// access_log resolves log_formats by name; unknown names fall
    /// back to combined).
    #[test]
    fn access_log_custom_format() {
        let root = test_root("accesslog-custom");
        let log_path = root.join("custom.log");
        let mut config = test_config_with_log(
            &root,
            Some(AccessLogConfig {
                path: log_path.clone(),
                format: "custom".to_string(),
            }),
        );
        // inject a log_format definition (cf. the parse_log_format compile product)
        let cfg = Arc::get_mut(&mut config).unwrap();
        cfg.log_formats.push((
            "custom".to_string(),
            crate::access_log::parse_log_format(&[
                r#"$remote_addr $request_method $request_uri $status $body_bytes_sent"#.to_string(),
            ])
            .unwrap(),
        ));
        let mut server = HttpServer::bind(config).unwrap();
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        handle.stop();
        jh.join().unwrap();

        let content = fs::read_to_string(&log_path).unwrap();
        assert_eq!(content.trim(), "127.0.0.1 GET /hello.txt 200 11");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn access_log_unopenable_disabled() {
        // log path unopenable (directory missing) → warn and disable, the server serves normally
        let root = test_root("accesslog-bad");
        let config = test_config_with_log(
            &root,
            Some(AccessLogConfig {
                path: root.join("no-such-dir").join("access.log"),
                format: "combined".to_string(),
            }),
        );
        let mut server = HttpServer::bind(config).unwrap();
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 200, "日志禁用不影响服务");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- static enhancements end-to-end ----

    #[test]
    fn dir_redirect_301_end_to_end() {
        let root = test_root("e2e301");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("index.html"), b"idx").unwrap();
        let (jh, handle, addr) = spawn(&root);

        // /sub (no trailing slash) → 301 + Location: /sub/
        let mut s = connect(addr);
        s.write_all(b"GET /sub HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 301);
        assert!(headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("location") && v == "/sub/"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conditional_304_end_to_end() {
        let root = test_root("e2e304");
        let (jh, handle, addr) = spawn(&root);

        // fetch hello.txt's mtime → If-Modified-Since (exact semantics → 304)
        let meta = fs::metadata(root.join("hello.txt")).unwrap();
        let lm = crate::response::format_http_date(
            meta.modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        );

        let mut s = connect(addr);
        s.write_all(format!("GET /hello.txt HTTP/1.1\r\nHost: t\r\nIf-Modified-Since: {}\r\nConnection: close\r\n\r\n", lm).as_bytes())
            .unwrap();
        let mut r = BufReader::new(s);
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 304);
        // 304 without Content-Length (cf. clear_content_length)
        assert!(!headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-length")));
        // Last-Modified kept
        assert!(headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("last-modified")));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn range_206_end_to_end() {
        let root = test_root("e2e206");
        let (jh, handle, addr) = spawn(&root);

        // hello.txt = "hello world" (11 bytes); bytes=0-4 → "hello"
        let mut s = connect(addr);
        s.write_all(
            b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=0-4\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 206);
        assert_eq!(resp.body, b"hello");
        assert_eq!(resp.header("Content-Range"), Some("bytes 0-4/11"));
        assert_eq!(resp.header("Content-Length"), Some("5"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Synchronous fast path: bodies ≤ SYNC_FILE_MAX are delivered inline
    /// within the request cycle (one write wave); boundary +1 falls back to
    /// the async streaming path. Content / CL / keep-alive reuse must be
    /// identical on both sides.
    #[test]
    fn sync_fastpath_small_file_boundary() {
        let root = test_root("sync-fast");
        let small: Vec<u8> = (0..SYNC_FILE_MAX as u32).map(|i| (i % 251) as u8).collect();
        fs::write(root.join("small.bin"), &small).unwrap();
        let mut big = small.clone();
        big.push(99); // SYNC_FILE_MAX + 1 → streaming path
        fs::write(root.join("big.bin"), &big).unwrap();
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);

        // small file (sync fast path): full body, keep-alive connection kept open
        s.write_all(b"GET /small.bin HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), SYNC_FILE_MAX as usize);
        assert_eq!(resp.body, small, "小文件快路径内容应完整有序");
        assert_eq!(
            resp.header("Content-Length"),
            Some(SYNC_FILE_MAX.to_string()).as_deref()
        );

        // keep-alive reuse after a sync-path response, then boundary +1 (streaming)
        s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), big.len());
        assert_eq!(resp.body, big, "边界+1 流式内容应完整有序");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Mid-offset Range on a small file goes through the sync fast path
    /// (offset read): 206 + exact sub-slice + CL.
    #[test]
    fn sync_fastpath_small_file_range_offset() {
        let root = test_root("sync-fast-range");
        fs::write(root.join("data.txt"), b"0123456789").unwrap();
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(
            b"GET /data.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=2-5\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 206);
        assert_eq!(resp.body, b"2345");
        assert_eq!(resp.header("Content-Range"), Some("bytes 2-5/10"));
        assert_eq!(resp.header("Content-Length"), Some("4"));
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Multi-range Range → 206 multipart/byteranges e2e (mirrors
    /// ngx_http_range_multipart_header/body)
    #[test]
    fn range_multi_multipart_end_to_end() {
        let root = test_root("e2e206multi");
        let (jh, handle, addr) = spawn(&root);

        // hello.txt = "hello world" (11 bytes); bytes=0-4,6-10
        let mut s = connect(addr);
        s.write_all(
            b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=0-4,6-10\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 206);
        let ct = resp.header("Content-Type").expect("Content-Type");
        assert!(ct.starts_with("multipart/byteranges; boundary="), "{}", ct);
        let boundary = ct.rsplit('=').next().unwrap();
        let expected = format!(
            "\r\n--{b}\r\nContent-Type: text/plain\r\nContent-Range: bytes 0-4/11\r\n\r\nhello\r\n--{b}\r\nContent-Type: text/plain\r\nContent-Range: bytes 6-10/11\r\n\r\nworld\r\n--{b}--\r\n",
            b = boundary
        );
        assert_eq!(String::from_utf8_lossy(&resp.body), expected);
        assert_eq!(
            resp.header("Content-Length"),
            Some(expected.len().to_string()).as_deref()
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn streamed_large_file_integrity() {
        let root = test_root("stream-big");
        // 1 MiB recognizable content (chunk-order check: each 4KiB segment's first byte = segment number)
        let big: Vec<u8> = (0..(1024 * 1024)).map(|i| (i / 4096) as u8).collect();
        fs::write(root.join("big.bin"), &big).unwrap();
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), big.len());
        assert_eq!(resp.body, big, "分块流式内容应完整有序");
        // keepalive: second request on the same connection (connection reused after streaming completes)
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"hello world");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// HEAD on a streamed file: headers only (CL = planned length;
    /// no body).
    #[test]
    fn head_streamed_file_headers_only() {
        let root = test_root("stream-head");
        fs::write(root.join("data.bin"), vec![7u8; 5000]).unwrap();
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(b"HEAD /data.bin HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 200);
        let cl: usize = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse().ok())
            .expect("CL 头");
        assert_eq!(cl, 5000);
        // EOF (no body)
        let mut byte = [0u8; 1];
        assert_eq!(r.read(&mut byte).unwrap(), 0, "HEAD 响应不应有 body");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn etag_on_end_to_end() {
        let root = test_root("e2eetag");
        let config = test_config_full(&root, None, true, false);
        let mut server = HttpServer::bind(config).unwrap();
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });

        // etag on → response carries ETag
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        let etag = resp.header("etag").expect("ETag 头").to_string();
        assert!(etag.starts_with('"') && etag.ends_with('"'));

        // If-None-Match match → 304 (new connection: the first request's Connection: close
        // already made the server close after writing)
        drop(r);
        drop(s);
        let mut s2 = connect(addr);
        s2.write_all(format!("GET /hello.txt HTTP/1.1\r\nHost: t\r\nIf-None-Match: {}\r\nConnection: close\r\n\r\n", etag).as_bytes())
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let (status, _) = read_head(&mut r2);
        assert_eq!(status, 304);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- error_page end-to-end ----

    fn server_config_with_error_pages(
        root: &Path,
        server_level: Option<Vec<ErrorPageConfig>>,
        http_level: Vec<ErrorPageConfig>,
    ) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: server_level,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: http_level,
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    #[test]
    fn error_page_internal_404() {
        let root = test_root("ep404");
        fs::write(root.join("404.html"), b"custom not found page").unwrap();
        let config = server_config_with_error_pages(
            &root,
            Some(vec![ErrorPageConfig {
                codes: vec![404],
                overwrite: None,
                target: "/404.html".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"GET /missing.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        // no "=" → keep the original error code (cf. err_status always overriding the handler status)
        assert_eq!(resp.status, 404);
        assert_eq!(resp.body, b"custom not found page");
        // target file extension infers Content-Type
        assert_eq!(resp.header("Content-Type"), Some("text/html"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_page_overwrite_200() {
        let root = test_root("ep200");
        fs::write(root.join("fallback.txt"), b"fallback body").unwrap();
        let config = server_config_with_error_pages(
            &root,
            Some(vec![ErrorPageConfig {
                codes: vec![404],
                overwrite: Some(200),
                target: "/fallback.txt".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"GET /missing.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200, "=200 覆盖原错误码");
        assert_eq!(resp.body, b"fallback body");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_page_external_redirect() {
        let root = test_root("epext");
        let config = server_config_with_error_pages(
            &root,
            Some(vec![ErrorPageConfig {
                codes: vec![404],
                overwrite: None,
                target: "http://example.com/404".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"GET /missing.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        // external target → 302 (overwrite non-3xx default) + Location
        assert_eq!(resp.status, 302);
        assert_eq!(resp.header("Location"), Some("http://example.com/404"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_page_target_missing_falls_back_builtin() {
        // target itself 404 → built-in error page (recursion protection, cf. error_page=1)
        let root = test_root("epmiss");
        let config = server_config_with_error_pages(
            &root,
            Some(vec![ErrorPageConfig {
                codes: vec![404],
                overwrite: None,
                target: "/no-such-page.html".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"GET /missing.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 404);
        // built-in page carries the anginx signature (cf. the special_response format)
        assert!(String::from_utf8_lossy(&resp.body).contains("404 Not Found"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_page_parse_error_400() {
        // http-level error_page 400: parse errors (invalid method) also use the custom page
        let root = test_root("ep400");
        fs::write(root.join("400.html"), b"bad request page").unwrap();
        let config = server_config_with_error_pages(
            &root,
            None,
            vec![ErrorPageConfig {
                codes: vec![400],
                overwrite: None,
                target: "/400.html".into(),
            }],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"BADDOWN / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 400);
        assert_eq!(resp.body, b"bad request page");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- error_page × upstream failure (synthesized statuses) ----

    /// Inline proxy config for the error_page × upstream tests:
    /// server-level proxy_pass + optional read-timeout override +
    /// error_page lists at both inheritance levels.
    fn proxy_error_page_config(
        root: &Path,
        backend_port: u16,
        read_timeout: Option<Duration>,
        server_level: Option<Vec<ErrorPageConfig>>,
        http_level: Vec<ErrorPageConfig>,
    ) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: server_level,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: Some(pp("127.0.0.1", backend_port, None)),
                proxy_timeout: crate::config::ProxyTimeoutOverride {
                    read: read_timeout,
                    ..Default::default()
                },
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: http_level,
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    #[test]
    fn proxy_timeout_error_page_server_level() {
        // upstream read timeout (headers never received) → the synthesized
        // 504 travels the special-response path: a server-level
        // `error_page 500 502 503 504 =500 /50x.html` intercepts it
        // (cf. ngx_http_upstream_finalize_request's `!u->header_sent` →
        // ngx_http_finalize_request → ngx_http_special_response_handler)
        let root = test_root("ep-proxy-timeout");
        fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
        let (backend_addr, _rx) = spawn_backend(|_| {
            std::thread::sleep(Duration::from_millis(1500));
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nL".to_vec()
        });
        let config = proxy_error_page_config(
            &root,
            backend_addr.port(),
            Some(Duration::from_millis(200)),
            Some(vec![ErrorPageConfig {
                codes: vec![500, 502, 503, 504],
                overwrite: Some(500),
                target: "/50x.html".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"GET /slow HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 500, "=500 应覆盖合成 504");
        assert_eq!(resp.body, b"custom 50x page");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn proxy_real_upstream_503_passes_through() {
        // a real upstream response (headers received) passes through as-is
        // for any status — cf. `proxy_intercept_errors` defaulting off;
        // error_page intercepts only the server-synthesized statuses (the
        // streaming path already ignores status codes — the buffered path
        // is consistent now). An http-level error_page 503 must NOT rewrite
        // the backend's response.
        let root = test_root("ep-proxy-pass");
        fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
        let (backend_addr, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 16\r\n\r\nbackend 503 body"
                .to_vec()
        });
        let config = proxy_error_page_config(
            &root,
            backend_addr.port(),
            None,
            None,
            vec![ErrorPageConfig {
                codes: vec![503],
                overwrite: None,
                target: "/50x.html".into(),
            }],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(
            resp.status, 503,
            "上游真实 503 应透传（intercept off 默认）"
        );
        assert_eq!(resp.body, b"backend 503 body");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chunked_error_page_server_level() {
        // a chunked body error (malformed size line → 400) resolves through
        // the server-level inheritance chain — the former global-only guard
        // skipped server-level error_page configs (the doc comment always
        // claimed the inheritance)
        let root = test_root("ep-chunked");
        fs::write(root.join("400.html"), b"custom 400 page").unwrap();
        let config = server_config_with_error_pages(
            &root,
            Some(vec![ErrorPageConfig {
                codes: vec![400],
                overwrite: None,
                target: "/400.html".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);

        let mut s = connect(addr);
        // GET (method validation precedes the body phase — the same
        // ordering as the 413 chunked test)
        s.write_all(
            b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nz\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 400);
        assert_eq!(resp.body, b"custom 400 page");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn h2_proxy_timeout_error_page() {
        // the h2 stream upstream read timeout → the synthesized failure
        // frame travels the error_page inheritance chain (h2_fail carries
        // the same special-response path as the HTTP/1 proxy_upstream_failed)
        let root = test_root("ep-h2-proxy-timeout");
        fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
        let (backend_addr, _rx) = spawn_backend(|_| {
            std::thread::sleep(Duration::from_millis(1500));
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nL".to_vec()
        });
        let config = proxy_error_page_config(
            &root,
            backend_addr.port(),
            Some(Duration::from_millis(200)),
            Some(vec![ErrorPageConfig {
                codes: vec![500, 502, 503, 504],
                overwrite: Some(500),
                target: "/50x.html".into(),
            }]),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/slow", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2-prior-knowledge", "-i"])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            text.contains("HTTP/2 500"),
            "h2 超时 error_page 拦截异常: {:?}",
            text
        );
        assert!(
            text.contains("custom 50x page"),
            "h2 error_page body 异常: {:?}",
            text
        );
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// proxy_intercept_errors on (cf. ngx_http_upstream_intercept_errors):
    /// a real upstream 503 matching the error_page list is intercepted —
    /// the backend response is discarded and the special-response path
    /// serves the custom page (the default-off pass-through is covered by
    /// proxy_real_upstream_503_passes_through).
    #[test]
    fn proxy_intercept_errors_buffered_intercepts_real_503() {
        let root = test_root("pie-buffered");
        fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
        let (ba, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 503 Service Temporarily Unavailable\r\nContent-Length: 16\r\n\r\nbackend 503 body"
                .to_vec()
        });
        let mut cfg = proxy_error_page_config(
            &root,
            ba.port(),
            None,
            Some(vec![ErrorPageConfig {
                codes: vec![503],
                overwrite: Some(500),
                target: "/50x.html".into(),
            }]),
            vec![],
        );
        Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 500, "intercept + =500 overwrite should apply");
        assert_eq!(
            resp.body, b"custom 50x page",
            "intercepted response should serve the custom page"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// proxy_intercept_errors on the streaming path: the intercept
    /// decision runs before the body is relayed (cf.
    /// ngx_http_upstream_process_header: test_next → intercept_errors →
    /// process_headers). A 503 with CL > READ_BUF_CAP starts streaming —
    /// the backend body must never reach the client.
    #[test]
    fn proxy_intercept_errors_streaming_intercepts_real_503() {
        let root = test_root("pie-stream");
        fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
        let (ba, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 503 Service Temporarily Unavailable\r\nContent-Length: 16384\r\n\r\n"
                .to_vec()
        });
        let mut cfg = proxy_error_page_config(
            &root,
            ba.port(),
            None,
            Some(vec![ErrorPageConfig {
                codes: vec![503],
                overwrite: Some(500),
                target: "/50x.html".into(),
            }]),
            vec![],
        );
        Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(
            resp.status, 500,
            "streaming intercept should apply before relay"
        );
        assert_eq!(
            resp.body, b"custom 50x page",
            "the backend body must never reach the client"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// proxy_intercept_errors over h2c: the stream takes the special-
    /// response path (h2_fail) for the intercepted upstream status —
    /// the client sees the overwrite status + the custom page frames.
    #[test]
    fn proxy_intercept_errors_h2_intercepts_real_503() {
        let root = test_root("pie-h2");
        fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
        let (ba, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 503 Service Temporarily Unavailable\r\nContent-Length: 16\r\n\r\nbackend 503 body"
                .to_vec()
        });
        let mut cfg = proxy_error_page_config(
            &root,
            ba.port(),
            None,
            Some(vec![ErrorPageConfig {
                codes: vec![503],
                overwrite: Some(500),
                target: "/50x.html".into(),
            }]),
            vec![],
        );
        Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
        let (jh, handle, addr) = spawn_config(cfg);

        let url = format!("http://{}/x", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2-prior-knowledge", "-i"])
            .arg(&url)
            .output()
            .expect("curl unavailable");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            text.contains("HTTP/2 500"),
            "h2 intercept should apply: {:?}",
            text
        );
        assert!(
            text.contains("custom 50x page"),
            "h2 intercept body mismatch: {:?}",
            text
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A 401 intercept carries the upstream WWW-Authenticate challenge
    /// (cf. ngx_http_upstream_intercept_errors copying
    /// u->headers_in.www_authenticate into r->headers_out).
    #[test]
    fn proxy_intercept_errors_401_carries_www_authenticate() {
        let root = test_root("pie-401");
        let (ba, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"demo\"\r\nContent-Length: 0\r\n\r\n"
                .to_vec()
        });
        let mut cfg = proxy_error_page_config(
            &root,
            ba.port(),
            None,
            Some(vec![ErrorPageConfig {
                codes: vec![401],
                overwrite: None,
                target: String::new(),
            }]),
            vec![],
        );
        Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 401, "401 intercept keeps the original status");
        assert_eq!(
            resp.header("WWW-Authenticate"),
            Some("Basic realm=\"demo\""),
            "the upstream challenge should ride along"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// h2 relay window gating (cf. the ngx_http_v2_filter_module
    /// limit = min(h2c->send_window, stream->send_window)): a large
    /// proxy response over h2c — beyond the 65535 default window — is
    /// emitted within the credit and resumed on the client's
    /// WINDOW_UPDATE. An unguarded relay overruns the client flow
    /// control (nghttp2 inside curl kills the session on an
    /// overrun), so the complete body arrival proves the gating.
    #[test]
    fn h2_proxy_large_response_respects_window() {
        let big: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let (ba, _rx) = spawn_backend(move |_| {
            let mut v =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", big2.len()).into_bytes();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config(
            None,
            vec![("/".to_string(), Some(pp("127.0.0.1", ba.port(), None)))],
        );
        let (jh, handle, addr) = spawn_config(cfg);

        let url = format!("http://{}/big", addr);
        // -sS: silent but surface transfer errors — on a timeout curl's
        // stderr reports the received byte count (diagnostics for the
        // CI-only flake: elapsed + bytes-received land in the panic)
        let t0 = std::time::Instant::now();
        let out = std::process::Command::new("curl")
            .args(["-sS", "--max-time", "20", "--http2-prior-knowledge"])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        let elapsed = t0.elapsed();
        assert!(
            out.status.success(),
            "curl 失败: {:?} 耗时 {:.1}s stderr: {}",
            out.status,
            elapsed.as_secs_f64(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            out.stdout.len(),
            big.len(),
            "h2 大响应应在窗口门控下完整到达"
        );
        assert_eq!(out.stdout, big, "h2 大响应内容不一致");

        handle.stop();
        jh.join().unwrap();
    }

    /// h2 relay window boundary (raw-frame client — curl/nghttp2
    /// tolerates an over-window send, so the end-to-end curl test
    /// cannot prove the gating): the client advertises the default
    /// 65535 window, consumes nothing and never sends a WINDOW_UPDATE
    /// — a gated relay emits exactly the credit and then waits in
    /// silence; an ungated one pushes the whole 200 KB body into the
    /// socket buffer (readable as over-window DATA).
    #[test]
    fn h2_proxy_window_boundary_holds_at_credit() {
        let big: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let (ba, _rx) = spawn_backend(move |_| {
            let mut v =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", big2.len()).into_bytes();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config(
            None,
            vec![("/".to_string(), Some(pp("127.0.0.1", ba.port(), None)))],
        );
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();

        // preface + SETTINGS + HEADERS(END_STREAM) — GET /big; no
        // WINDOW_UPDATE is ever sent (the literal new-name form keeps
        // the test independent of the encoder API)
        use crate::h2::frame::{flags, write_frame, FrameType};
        let mut req = PREFACE.to_vec();
        write_frame(FrameType::Settings, 0, 0, &[], &mut req);
        let mut block = Vec::new();
        for (n, v) in [
            (":method", &b"GET"[..]),
            (":path", &b"/big"[..]),
            (":scheme", &b"http"[..]),
            (":authority", &b"t"[..]),
        ] {
            block.push(0x00);
            block.push(n.len() as u8);
            block.extend_from_slice(n.as_bytes());
            block.push(v.len() as u8);
            block.extend_from_slice(v);
        }
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS | flags::END_STREAM,
            1,
            &block,
            &mut req,
        );
        s.write_all(&req).unwrap();

        // read until the wire goes quiet (the gated relay stops at the
        // credit and waits for a WINDOW_UPDATE that never comes)
        let mut buf = Vec::new();
        let mut tmp = [0u8; 16384];
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match s.read(&mut tmp) {
                Ok(0) => {
                    handle.stop();
                    jh.join().unwrap();
                    panic!("unexpected EOF — the gated relay should wait for WINDOW_UPDATE");
                }
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    handle.stop();
                    jh.join().unwrap();
                    panic!("read error: {e}");
                }
            }
            if Instant::now() > deadline {
                break;
            }
        }
        // sum the DATA frame payloads
        let mut data_total = 0usize;
        let mut off = 0;
        while off + 9 <= buf.len() {
            let len = ((buf[off] as usize) << 16)
                | ((buf[off + 1] as usize) << 8)
                | buf[off + 2] as usize;
            let ftype = buf[off + 3];
            if off + 9 + len > buf.len() {
                break;
            }
            if ftype == 0x0 {
                data_total += len;
            }
            off += 9 + len;
        }
        handle.stop();
        jh.join().unwrap();
        // credit = the default 65535 window (both levels); an ungated
        // relay would have pushed the full 200000 into the buffer
        assert_eq!(
            data_total, 65535,
            "gated relay should stop at the credit boundary (ungated: 200000)"
        );
    }

    /// Read until the peer closes (EOF), the wire goes quiet (`idle`
    /// without data), or the budget expires — the shared drain of the
    /// socket-pressure tests (a write that hits EAGAIN must wait for
    /// POLLOUT and complete once the peer drains, cf. ngx_retry_write;
    /// a dropped write closes short or stalls until the budget).
    fn drain_to(mut s: &TcpStream, idle: Duration, budget: Duration) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 16384];
        let deadline = Instant::now() + budget;
        let mut last_data = Instant::now();
        while Instant::now() < deadline {
            match s.read(&mut tmp) {
                Ok(0) => break, // peer closed (Connection: close)
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    last_data = Instant::now();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if last_data.elapsed() >= idle {
                        break;
                    }
                }
                Err(_) => break, // reset/error — the assert below reports
            }
        }
        buf
    }

    /// h2 relay under socket-buffer pressure (the CI flake's shape): the
    /// client grants the connection-level window up front and the
    /// stream-level window after dispatch, then holds the read side —
    /// the relay pushes the remaining body into the socket until the
    /// buffer fills; the write must wait for POLLOUT and complete once
    /// the client drains (an EAGAIN give-up leaves the body short).
    #[test]
    fn h2_proxy_relay_completes_under_socket_pressure() {
        const BODY: usize = 600_000;
        let big: Vec<u8> = (0..BODY).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let (ba, _rx) = spawn_backend(move |_| {
            let mut v =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", big2.len()).into_bytes();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config(
            None,
            vec![("/".to_string(), Some(pp("127.0.0.1", ba.port(), None)))],
        );
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        use crate::h2::frame::{flags, write_frame, FrameType};
        // burst 1: preface + SETTINGS + HEADERS(GET /big) + the
        // connection-level grant (stream-level entries do not exist yet —
        // a stream WU here would be discarded per RFC §6.9)
        let mut req = PREFACE.to_vec();
        write_frame(FrameType::Settings, 0, 0, &[], &mut req);
        let mut block = Vec::new();
        for (n, v) in [
            (":method", &b"GET"[..]),
            (":path", &b"/big"[..]),
            (":scheme", &b"http"[..]),
            (":authority", &b"t"[..]),
        ] {
            block.push(0x00);
            block.push(n.len() as u8);
            block.extend_from_slice(n.as_bytes());
            block.push(v.len() as u8);
            block.extend_from_slice(v);
        }
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS | flags::END_STREAM,
            1,
            &block,
            &mut req,
        );
        write_frame(
            FrameType::WindowUpdate,
            0,
            0,
            &(600_000u32).to_be_bytes(),
            &mut req,
        );
        s.write_all(&req).unwrap();
        // let the first feed dispatch the stream (the stream-window
        // entry exists from then on), then grant the stream-level window
        // repeatedly — excess grants are harmless, a dropped one is not
        std::thread::sleep(Duration::from_millis(300));
        let mut wu = Vec::new();
        for _ in 0..3 {
            wu.clear();
            write_frame(
                FrameType::WindowUpdate,
                0,
                1,
                &(600_000u32).to_be_bytes(),
                &mut wu,
            );
            s.write_all(&wu).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        }
        // hold: the relay pushes the remaining body into the socket
        // buffer untouched — the write side must absorb the pressure
        // without dropping the stream
        std::thread::sleep(Duration::from_millis(500));
        // drain everything; collect the DATA payloads + watch END_STREAM
        let mut buf = Vec::new();
        let mut tmp = [0u8; 16384];
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut end_stream = false;
        let mut data_total = 0usize;
        let mut payload: Vec<u8> = Vec::new();
        while Instant::now() < deadline && !end_stream {
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
            }
            // parse the complete frames seen so far
            let mut off = 0;
            while off + 9 <= buf.len() {
                let len = ((buf[off] as usize) << 16)
                    | ((buf[off + 1] as usize) << 8)
                    | buf[off + 2] as usize;
                let ftype = buf[off + 3];
                let fflags = buf[off + 4];
                if off + 9 + len > buf.len() {
                    break;
                }
                if ftype == 0x0 {
                    data_total += len;
                    payload.extend_from_slice(&buf[off + 9..off + 9 + len]);
                    if (fflags & 0x1) != 0 {
                        end_stream = true;
                    }
                }
                off += 9 + len;
            }
            buf.drain(..off);
        }
        handle.stop();
        jh.join().unwrap();
        assert!(
            end_stream,
            "h2 压力测试：END_STREAM 应到达（写被丢弃则停滞）"
        );
        assert_eq!(
            data_total, BODY,
            "h2 压力测试：DATA 总量应为完整 body（写被丢弃则短收）"
        );
        assert_eq!(payload, big, "h2 压力测试：body 内容不一致");
    }

    /// h1 proxy streaming under socket-buffer pressure — the same
    /// mechanism as the h2 test on the ProxyStreaming write path: the
    /// client holds its read side while the relay pushes the body into
    /// the socket, then drains (Connection: close ends the exchange at
    /// EOF). A write that gives up on EAGAIN leaves the body short.
    #[test]
    fn h1_proxy_stream_completes_under_socket_pressure() {
        const BODY: usize = 600_000;
        let big: Vec<u8> = (0..BODY).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let (ba, _rx) = spawn_backend(move |_| {
            let mut v =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", big2.len()).into_bytes();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config(
            None,
            vec![("/".to_string(), Some(pp("127.0.0.1", ba.port(), None)))],
        );
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        // hold the read side: the relay pushes the body into the socket
        // buffer untouched — the write side must absorb the pressure
        std::thread::sleep(Duration::from_millis(500));
        let buf = drain_to(&s, Duration::from_millis(1500), Duration::from_secs(20));
        handle.stop();
        jh.join().unwrap();
        let sep = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("h1 压力测试：响应头应完整到达");
        let head = String::from_utf8_lossy(&buf[..sep]).into_owned();
        let body = &buf[sep + 4..];
        assert!(head.contains("200"), "h1 压力测试：状态应为 200: {}", head);
        assert_eq!(
            body.len(),
            BODY,
            "h1 压力测试：body 应完整（写被丢弃则短收）"
        );
        assert_eq!(body, &big[..], "h1 压力测试：body 内容不一致");
    }

    /// h1 static file under socket-buffer pressure — the same mechanism
    /// on the Writing-state response path (the streaming file source
    /// commits each chunk through commit_write → register_write).
    #[test]
    fn h1_static_completes_under_socket_pressure() {
        const BODY: usize = 600_000;
        let dir = test_root("pressure-static");
        let big: Vec<u8> = (0..BODY).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("big.bin"), &big).unwrap();
        let cfg = test_config(&dir);
        let (jh, handle, addr) = spawn_config(cfg);

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        // hold the read side: the file source pushes chunks into the
        // socket buffer untouched
        std::thread::sleep(Duration::from_millis(500));
        let buf = drain_to(&s, Duration::from_millis(1500), Duration::from_secs(20));
        handle.stop();
        jh.join().unwrap();
        let sep = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("h1 静态压力测试：响应头应完整到达");
        let head = String::from_utf8_lossy(&buf[..sep]).into_owned();
        let body = &buf[sep + 4..];
        assert!(
            head.contains("200"),
            "h1 静态压力测试：状态应为 200: {}",
            head
        );
        assert!(
            head.contains(&BODY.to_string()),
            "h1 静态压力测试：Content-Length 应为 {}",
            BODY
        );
        assert_eq!(
            body.len(),
            BODY,
            "h1 静态压力测试：body 应完整（写被丢弃则短收）"
        );
        assert_eq!(body, &big[..], "h1 静态压力测试：body 内容不一致");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- request body (discard) end-to-end ----

    fn body_config(root: &Path, max_body: Option<u64>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: max_body,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: max_body.unwrap_or(crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE),
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    #[test]
    fn body_discard_same_chunk() {
        // request line + header + body all in one chunk (consumed-offset distinction check)
        let root = test_root("body1");
        let (jh, handle, addr) = spawn_config(body_config(&root, None));

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\nworld")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn body_split_reads() {
        // header and body arriving across multiple reads (body phase accumulates across reads)
        let root = test_root("body2");
        let (jh, handle, addr) = spawn_config(body_config(&root, None));

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 11\r\n\r\nhel")
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        s.write_all(b"lo wo").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        s.write_all(b"rld").unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn body_too_large_413() {
        // client_max_body_size 4: CL 10 → 413 + force close
        let root = test_root("body413");
        let (jh, handle, addr) = spawn_config(body_config(&root, Some(4)));

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 10\r\n\r\n0123456789")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 413);
        assert_eq!(resp.header("Connection"), Some("close"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keepalive_after_body_discard() {
        // after the body is read out, keepalive next request works (parse-pipeline reset check)
        let root = test_root("bodyka");
        let (jh, handle, addr) = spawn_config(body_config(&root, None));

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\nworld")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        // second request on the same connection (no body)
        s.write_all(b"GET /index.html HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"<h1>index</h1>");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- alias end-to-end ----

    #[test]
    fn alias_location_end_to_end() {
        let root = test_root("alias");
        let alias_dir = root.join("pic");
        fs::create_dir_all(&alias_dir).unwrap();
        fs::write(alias_dir.join("a.txt"), b"alias body").unwrap();
        fs::write(alias_dir.join("index.html"), b"alias index").unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    kind: LocationKind::Prefix,
                    fastcgi: Default::default(),
                    regex: None,
                    prefix: "/images/".into(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    alias: Some(alias_dir.clone()),
                    try_files: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: None,
                    proxy_timeout: Default::default(),
                    keepalive_timeout: None,
                    client_header_timeout: None,
                    sendfile: None,
                    proxy_intercept_errors: None,
                    resolver: None,
                    resolver_timeout: None,
                    max_ranges: None,
                    next_upstream: None,
                    next_upstream_tries: None,
                    next_upstream_timeout: None,
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // /images/a.txt → a.txt inside the alias directory (prefix replacement)
        let mut s = connect(addr);
        s.write_all(b"GET /images/a.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"alias body");

        // /images/ (directory) → alias-directory index (inheriting the server-level index)
        let mut s2 = connect(addr);
        s2.write_all(b"GET /images/ HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"alias index");

        // outside the location → root path (cf. the root/alias dual-path dispatch)
        let mut s3 = connect(addr);
        s3.write_all(b"GET /index.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r3 = BufReader::new(s3);
        let resp3 = read_message(&mut r3);
        assert_eq!(resp3.status, 200);
        assert_eq!(resp3.body, b"<h1>index</h1>");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Regex location + alias capture variables (mirrors
    /// ngx_http_sub_variables: `location ~ ^/img/(.+)$ { alias
    /// /picdir/$1; }` — $1 substitution; the alias is the whole
    /// expansion result with no prefix stripping).
    #[test]
    fn regex_alias_capture_variable() {
        let root = test_root("regrx_alias");
        let picdir = root.join("picdir");
        fs::create_dir_all(picdir.join("sub")).unwrap();
        fs::write(picdir.join("sub").join("a.txt"), b"CAPTURED").unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    kind: LocationKind::Regex,
                    fastcgi: Default::default(),
                    regex: Some(crate::config::compile_regex(r"^/img/(.+)$", false).unwrap()),
                    prefix: r"^/img/(.+)$".into(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    // $1 capture variable (PathBuf carries the template text)
                    alias: Some(PathBuf::from(format!("{}/$1", picdir.display()))),
                    try_files: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: None,
                    proxy_timeout: Default::default(),
                    keepalive_timeout: None,
                    client_header_timeout: None,
                    sendfile: None,
                    proxy_intercept_errors: None,
                    resolver: None,
                    resolver_timeout: None,
                    max_ranges: None,
                    next_upstream: None,
                    next_upstream_tries: None,
                    next_upstream_timeout: None,
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // /img/sub/a.txt → $1 = "sub/a.txt" → picdir/sub/a.txt
        let mut s = connect(addr);
        s.write_all(b"GET /img/sub/a.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"CAPTURED");

        // miss file → 404 (the capture-expanded path does not exist)
        let mut s2 = connect(addr);
        s2.write_all(b"GET /img/nope.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        assert_eq!(read_message(&mut r2).status, 404);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- location regex/exact end-to-end (cf. the find_location selection algorithm) ----

    #[test]
    fn regex_and_exact_location_end_to_end() {
        let root = test_root("regrx");
        let rroot = root.join("rroot");
        let eroot = root.join("eroot");
        fs::create_dir_all(&rroot).unwrap();
        fs::create_dir_all(&eroot).unwrap();
        // root semantics: file = root + full uri (prefix stripping belongs to alias) —
        // /r/hello.txt via the regex location (root=rroot) → rroot/r/hello.txt
        fs::create_dir_all(rroot.join("r")).unwrap();
        fs::write(rroot.join("r").join("hello.txt"), b"regex body").unwrap();
        fs::write(eroot.join("exact.txt"), b"exact body").unwrap();

        let mk_loc = |kind: LocationKind,
                      prefix: &str,
                      rx: Option<crate::config::CompiledRegex>,
                      rt: Option<PathBuf>| {
            LocationConfig {
                concat: Default::default(),
                sub_filter: Default::default(),
                kind,
                fastcgi: Default::default(),
                regex: rx,
                if_modified_since: None,
                prefix: prefix.into(),
                root: rt,
                index: None,
                etag: None,
                autoindex: None,
                error_pages: None,
                client_max_body_size: None,
                alias: None,
                try_files: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![
                    mk_loc(LocationKind::Prefix, "/", None, None),
                    mk_loc(
                        LocationKind::Regex,
                        r"^/r/",
                        Some(crate::config::compile_regex(r"^/r/", false).unwrap()),
                        Some(rroot.clone()),
                    ),
                    mk_loc(LocationKind::Exact, "/exact.txt", None, Some(eroot.clone())),
                ],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        let get = |path: &str| {
            let mut s = connect(addr);
            s.write_all(
                format!(
                    "GET {} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
                    path
                )
                .as_bytes(),
            )
            .unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r)
        };

        // prefix "/" (no more specific match) → server root
        let resp = get("/hello.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        // regex ^/r/ beats prefix "/" → rroot
        let resp = get("/r/hello.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"regex body");
        // exact = /exact.txt wins immediately → eroot
        let resp = get("/exact.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"exact body");
        // regex hit but file missing → 404 (inside rroot)
        let resp = get("/r/none.txt");
        assert_eq!(resp.status, 404);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prefer_prefix_beats_regex_end_to_end() {
        let root = test_root("privrx");
        let rt = root.join("rt");
        let pt = root.join("pt");
        fs::create_dir_all(&rt).unwrap();
        fs::create_dir_all(&pt).unwrap();
        fs::write(rt.join("other.txt"), b"regex other").unwrap();
        // root + full uri: /priv/a.txt via the ^~ location (root=pt) → pt/priv/a.txt
        fs::create_dir_all(pt.join("priv")).unwrap();
        fs::write(pt.join("priv").join("a.txt"), b"prefer body").unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![
                    LocationConfig {
                        concat: Default::default(),
                        sub_filter: Default::default(),
                        kind: LocationKind::Regex,
                        fastcgi: Default::default(),
                        regex: Some(crate::config::compile_regex(r"\.txt$", false).unwrap()),
                        if_modified_since: None,
                        prefix: r"\.txt$".into(),
                        root: Some(rt.clone()),
                        index: None,
                        etag: None,
                        autoindex: None,
                        error_pages: None,
                        client_max_body_size: None,
                        alias: None,
                        try_files: None,
                        gzip: crate::config::GzipOverride::default(),
                        proxy_pass: None,
                        proxy_timeout: Default::default(),
                        keepalive_timeout: None,
                        client_header_timeout: None,
                        sendfile: None,
                        proxy_intercept_errors: None,
                        resolver: None,
                        resolver_timeout: None,
                        max_ranges: None,
                        next_upstream: None,
                        next_upstream_tries: None,
                        next_upstream_timeout: None,
                    },
                    LocationConfig {
                        concat: Default::default(),
                        sub_filter: Default::default(),
                        kind: LocationKind::PreferPrefix,
                        fastcgi: Default::default(),
                        regex: None,
                        if_modified_since: None,
                        prefix: "/priv/".into(),
                        root: Some(pt.clone()),
                        index: None,
                        etag: None,
                        autoindex: None,
                        error_pages: None,
                        client_max_body_size: None,
                        alias: None,
                        try_files: None,
                        gzip: crate::config::GzipOverride::default(),
                        proxy_pass: None,
                        proxy_timeout: Default::default(),
                        keepalive_timeout: None,
                        client_header_timeout: None,
                        sendfile: None,
                        proxy_intercept_errors: None,
                        resolver: None,
                        resolver_timeout: None,
                        max_ranges: None,
                        next_upstream: None,
                        next_upstream_tries: None,
                        next_upstream_timeout: None,
                    },
                ],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        let get = |path: &str| {
            let mut s = connect(addr);
            s.write_all(
                format!(
                    "GET {} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
                    path
                )
                .as_bytes(),
            )
            .unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r)
        };

        // ^~ /priv/ skips regex (cf. noregex) → pt
        let resp = get("/priv/a.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"prefer body");
        // no ^~ prefix hit → regex \.txt$ → rt
        let resp = get("/other.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"regex other");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- HTTP/1.1 pipelining e2e (cf. ngx_http_keepalive_handler) ----

    /// Two pipelined requests in one segment: request 1's trailing
    /// bytes (request 2) are kept → response write completion +
    /// keepalive transition re-feed → sequential double response.
    #[test]
    fn pipelined_requests_same_segment() {
        let root = test_root("pipe");
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(
            b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\nGET /index.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"hello world");
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"<h1>index</h1>");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// pipelining + CL body: request 1 (POST with body) and request
    /// 2 batched in one segment — the body forwarded upstream is
    /// exactly the CL bytes (no request-2 contamination); request 2
    /// is served normally via re-feed (no proxy location → static
    /// 404).
    #[test]
    fn pipelined_with_cl_body() {
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            // forwarded upstream request: body exactly "payload" (CL truncation — without request 2's bytes)
            assert!(
                req.ends_with(b"payload"),
                "上游请求尾异常（body 污染）: {:?}",
                req
            );
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(!s.contains("/static-x"), "请求 2 字节混入上游: {:?}", req);
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nU".to_vec()
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/api/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(
            b"POST /api/x HTTP/1.1\r\nHost: t\r\nContent-Length: 7\r\n\r\npayloadGET /static-x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"U");
        // request 2 parsed via re-feed (static → root missing → 404)
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 404);
        let _ = backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    /// chunked request body + pipelining: bytes beyond the
    /// terminating chunk = request 2, served normally via re-feed
    /// (mirrors ngx_http_keepalive_handler; validates the surplus-
    /// byte fix — the original implementation dropped them, hanging
    /// request 2).
    #[test]
    fn pipelined_after_chunked_body() {
        let root = test_root("pipe-chunked");
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(
            b"GET /up HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\nGET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        // request 1: /up missing → 404 (chunked body discard semantics still run)
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 404);
        // request 2: bytes after the terminating chunk re-fed → served normally
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"hello world");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- try_files end-to-end ----

    fn try_files_config(root: &Path, tf: Vec<String>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    kind: LocationKind::Prefix,
                    fastcgi: Default::default(),
                    regex: None,
                    prefix: "/".into(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    alias: None,
                    try_files: Some(tf),
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: None,
                    proxy_timeout: Default::default(),
                    keepalive_timeout: None,
                    client_header_timeout: None,
                    sendfile: None,
                    proxy_intercept_errors: None,
                    resolver: None,
                    resolver_timeout: None,
                    max_ranges: None,
                    next_upstream: None,
                    next_upstream_tries: None,
                    next_upstream_timeout: None,
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    #[test]
    fn try_files_uri_dir_fallback() {
        let root = test_root("tryfiles");
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::write(root.join("subdir").join("index.html"), b"idx").unwrap();

        let config = try_files_config(
            &root,
            vec!["$uri".into(), "$uri/".into(), "/index.html".into()],
        );
        let (jh, handle, addr) = spawn_config(config);

        // $uri hit: /hello.txt
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");

        // $uri/ hit: /subdir (directory) → directory handling → index
        let mut s2 = connect(addr);
        s2.write_all(b"GET /subdir HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"idx");

        // last-position fallback: /missing → internal redirect /index.html
        let mut s3 = connect(addr);
        s3.write_all(b"GET /missing HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r3 = BufReader::new(s3);
        let resp3 = read_message(&mut r3);
        assert_eq!(resp3.status, 200);
        assert_eq!(resp3.body, b"<h1>index</h1>");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn try_files_code_fallback_404() {
        let root = test_root("tryfiles404");
        let config = try_files_config(&root, vec!["$uri".into(), "=404".into()]);
        let (jh, handle, addr) = spawn_config(config);

        // $uri hit → 200
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 200);

        // miss → =404
        let mut s2 = connect(addr);
        s2.write_all(b"GET /missing HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        assert_eq!(read_message(&mut r2).status, 404);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// try_files edges: literal relative-path arguments participate
    /// in stat (mirrors the handler loop's non-`$uri` branch) + a
    /// missing named location → 500 (mirrors ngx_http_named_location
    /// "could not find").
    #[test]
    fn try_files_literal_and_missing_named() {
        let root = test_root("tryfiles-edge");

        // literal path first-position hit (non-$uri forms participate in stat)
        let config = try_files_config(&root, vec!["/hello.txt".into(), "=404".into()]);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.write_all(b"GET /anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        handle.stop();
        jh.join().unwrap();

        // named location missing → 500
        let config = try_files_config(&root, vec!["$uri".into(), "@nope".into()]);
        let (jh, handle, addr) = spawn_config(config);
        let mut s2 = connect(addr);
        s2.write_all(b"GET /missing HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        assert_eq!(read_message(&mut r2).status, 500);
        handle.stop();
        jh.join().unwrap();

        let _ = fs::remove_dir_all(&root);
    }

    /// Named-location e2e (mirrors ngx_http_named_location: keep
    /// the original URI, swap loc_conf): try_files @fallback and
    /// error_page 404 @notfound both serve the original request URI
    /// from the named location's root.
    #[test]
    fn named_location_try_files_and_error_page() {
        let root = test_root("named_loc");
        let fb = root.join("fb");
        let nf = root.join("nf");
        fs::create_dir_all(&fb).unwrap();
        fs::create_dir_all(&nf).unwrap();
        fs::write(fb.join("x"), b"FALLBACK").unwrap();
        fs::write(nf.join("missing.html"), b"NF-PAGE").unwrap();

        let loc = |kind: LocationKind,
                   prefix: &str,
                   root: Option<&Path>,
                   try_files: Option<Vec<String>>| LocationConfig {
            concat: Default::default(),
            sub_filter: Default::default(),
            kind,
            fastcgi: Default::default(),
            regex: None,
            if_modified_since: None,
            prefix: prefix.into(),
            root: root.map(|p| p.to_path_buf()),
            index: None,
            etag: None,
            autoindex: None,
            error_pages: None,
            client_max_body_size: None,
            alias: None,
            try_files,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![
                    loc(
                        LocationKind::Prefix,
                        "/",
                        None,
                        Some(vec!["$uri".into(), "@fallback".into()]),
                    ),
                    loc(LocationKind::Named, "fallback", Some(&fb), None),
                    loc(LocationKind::Named, "notfound", Some(&nf), None),
                ],
                etag: false,
                autoindex: false,
                error_pages: Some(vec![ErrorPageConfig {
                    codes: vec![404],
                    overwrite: None,
                    target: "@notfound".into(),
                }]),
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // try_files @fallback: /x main-root miss → named-loc root serves the original URI
        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"FALLBACK");

        // error_page 404 @notfound: /missing.html → try_files fallback 404
        // → named loc serves the original URI (status 404 always overrides)
        let mut s2 = connect(addr);
        s2.write_all(b"GET /missing.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 404);
        assert_eq!(resp2.body, b"NF-PAGE");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- gzip end-to-end ----

    #[test]
    fn gzip_end_to_end() {
        let root = test_root("gzip");
        // 200 bytes of compressible content (>= default min_length 20; text/html hits
        // the default gzip_types)
        let original: Vec<u8> = std::iter::repeat_n(b'a', 200).collect();
        fs::write(root.join("page.html"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride {
                    enabled: Some(true),
                    ..Default::default()
                },
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // Accept-Encoding: gzip → Content-Encoding: gzip + compressed body
        let mut s = connect(addr);
        s.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert!(resp.body.len() < original.len(), "重复内容应显著压缩");
        // decompression verification
        let mut dec = flate2::read::GzDecoder::new(&resp.body[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
        assert_eq!(out, original);
        // cf. the gzip chain: CL cleared → Transfer-Encoding: chunked
        // (streaming compression length unpredictable)
        assert_eq!(resp.header("Transfer-Encoding"), Some("chunked"));
        assert_eq!(resp.header("Content-Length"), None);

        // no Accept-Encoding → not compressed
        let mut s2 = connect(addr);
        s2.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.header("Content-Encoding"), None);
        assert_eq!(resp2.body, original);

        // HEAD + AE gzip → not compressed (no-body semantics), CL = original length
        let mut s3 = connect(addr);
        s3.write_all(b"HEAD /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r3 = BufReader::new(s3);
        let (status, headers) = read_head(&mut r3);
        assert_eq!(status, 200);
        assert!(!headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-encoding")));
        assert!(headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("content-length") && v == "200"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Multi-chunk streaming compression (mirrors the gzip filter
    /// chunk chain): a file > READ_BUF_CAP → the read loop feeds the
    /// encoder in multiple chunks (cross-chunk zlib state + chunked
    /// framing concatenation); 206 Range requests are not compressed
    /// (mirrors the vendor status set {200,403,404}).
    #[test]
    fn gzip_multi_chunk_and_206_skip() {
        let root = test_root("gzip-multi");
        // 100KB repeated content (> 8KB read buffer → multiple chunks)
        let original: Vec<u8> = b"abcdefgh".iter().copied().cycle().take(102400).collect();
        fs::write(root.join("big.html"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride {
                    enabled: Some(true),
                    ..Default::default()
                },
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // full GET + AE → chunked streaming compression
        let mut s = connect(addr);
        s.write_all(b"GET /big.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert!(
            resp.body.len() < 1024,
            "重复内容应压缩到极小: {}",
            resp.body.len()
        );
        let mut dec = flate2::read::GzDecoder::new(&resp.body[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
        assert_eq!(out, original);

        // Range request → 206 not compressed (cf. the vendor status set)
        let mut s2 = connect(addr);
        s2.write_all(b"GET /big.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nRange: bytes=0-99\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 206);
        assert_eq!(resp2.header("Content-Encoding"), None);
        assert_eq!(resp2.body.len(), 100);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// sendfile zero-copy (mirrors ngx_http_core_module's sendfile
    /// directive + the Linux splice chain): sendfile on → static
    /// files delivered via io_uring splice (byte-exact + exact Range
    /// 206); when gzip applies the paths are mutually exclusive —
    /// compression falls back to the copy path (a copy is
    /// required).
    #[test]
    fn sendfile_splice_end_to_end() {
        let root = test_root("sendfile");
        let original: Vec<u8> = b"splice-me-0123456789"
            .iter()
            .copied()
            .cycle()
            .take(102400)
            .collect();
        fs::write(root.join("big.txt"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                sendfile: Some(true),
                proxy_intercept_errors: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride {
                    enabled: Some(true),
                    types: Some(vec!["text/plain".into()]),
                    ..Default::default()
                },
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // no AE → not compressed → splice path: byte-exact
        let mut s = connect(addr);
        s.write_all(b"GET /big.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, original, "splice 交付字节不一致");

        // Range → 206 splice (lseek start) exact
        let mut s2 = connect(addr);
        s2.write_all(b"GET /big.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=100-199\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 206);
        assert_eq!(resp2.body, &original[100..200], "splice Range 不一致");

        // AE gzip → gzip applies → mutually exclusive (compression path, not splice)
        let mut s3 = connect(addr);
        s3.write_all(b"GET /big.txt HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r3 = BufReader::new(s3);
        let resp3 = read_message(&mut r3);
        assert_eq!(resp3.header("Content-Encoding"), Some("gzip"));
        let mut dec = flate2::read::GzDecoder::new(&resp3.body[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
        assert_eq!(out, original);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// gzip_vary (mirrors ngx_http_header_filter's r->gzip_vary +
    /// clcf->gzip_vary): directive on → compressed responses append
    /// Vary: Accept-Encoding; uncompressed responses do not (mirrors
    /// gzip_vary being set only when compression actually
    /// happens).
    #[test]
    fn gzip_vary_end_to_end() {
        let root = test_root("gzipvary");
        let original: Vec<u8> = std::iter::repeat_n(b'q', 200).collect();
        fs::write(root.join("page.html"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                proxy_intercept_errors: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride {
                    enabled: Some(true),
                    vary: Some(true),
                    ..Default::default()
                },
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // compressed → Vary: Accept-Encoding
        let mut s = connect(addr);
        s.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert_eq!(resp.header("Vary"), Some("Accept-Encoding"));

        // uncompressed (no AE) → no Vary
        let mut s2 = connect(addr);
        s2.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.header("Content-Encoding"), None);
        assert_eq!(resp2.header("Vary"), None);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// sub_filter e2e (mirrors ngx_http_sub_filter_module):
    /// materialized replacement on streamed static files + CL
    /// recomputation, once on/off semantics, types filtering
    /// (default text/html — text/plain not replaced),
    /// `sub_filter_types` explicit override, HEAD not replaced
    /// (header_only — CL keeps the original length).
    #[test]
    fn sub_filter_end_to_end() {
        let root = test_root("subfilter");
        fs::write(root.join("page.html"), b"foo foo foo").unwrap();
        fs::write(root.join("plain.txt"), b"foo foo").unwrap();

        fn sf_server(root: &Path, sub_filter: crate::config::SubFilterOverride) -> ServerConfig {
            ServerConfig {
                sub_filter,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        }
        let one = || Some(vec![("foo".to_string(), "foobar".to_string())]);

        // single-server instantiation + startup (4 scenarios, each on its own port)
        let serve = |ov: crate::config::SubFilterOverride| {
            let config = Arc::new(HttpConfig {
                sub_filter: Default::default(),

                if_modified_since: Default::default(),
                servers: vec![sf_server(&root, ov)],
                access_log: None,
                log_formats: Vec::new(),
                error_pages: vec![],
                client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
                gzip: crate::gzip::GzipConfig::default(),
                upstreams: vec![],
                module_kv: Vec::new(),
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: crate::config::DEFAULT_MAX_RANGES,
                next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
                next_upstream_tries: 0,
                next_upstream_timeout: std::time::Duration::ZERO,
            });
            spawn_config(config)
        };
        let fetch = |addr: SocketAddr, req: &[u8]| -> Resp {
            let mut s = connect(addr);
            s.write_all(req).unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r)
        };

        // A: once default on — only the first occurrence replaced (streaming file materialized + CL recomputed)
        let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
            subs: one(),
            ..Default::default()
        });
        let resp = fetch(
            addr,
            b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"foobar foo foo");
        assert_eq!(resp.header("Content-Length"), Some("14"));
        // HEAD: no replacement — CL keeps the original file length
        let mut s = connect(addr);
        s.write_all(b"HEAD /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 200);
        assert!(headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("content-length") && v == "11"));
        handle.stop();
        jh.join().unwrap();

        // B: once off — all occurrences replaced
        let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
            subs: one(),
            once: Some(false),
            ..Default::default()
        });
        let resp = fetch(
            addr,
            b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.body, b"foobar foobar foobar");
        assert_eq!(resp.header("Content-Length"), Some("20"));
        handle.stop();
        jh.join().unwrap();

        // C: default types (text/html) — text/plain not replaced
        let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
            subs: one(),
            ..Default::default()
        });
        let resp = fetch(
            addr,
            b"GET /plain.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.body, b"foo foo");
        handle.stop();
        jh.join().unwrap();

        // D: sub_filter_types explicit text/plain — replacement applies (once default on)
        let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
            subs: one(),
            types: Some(vec!["text/plain".into()]),
            ..Default::default()
        });
        let resp = fetch(
            addr,
            b"GET /plain.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.body, b"foobar foo");
        handle.stop();
        jh.join().unwrap();

        let _ = fs::remove_dir_all(&root);
    }

    /// concat e2e (mirrors ngx_http_concat_module): multi-file
    /// merged delivery (delimiter-separated), unique dedup, missing
    /// file 404, and fallback to static serving (404) when concat
    /// is off.
    #[test]
    fn concat_end_to_end() {
        let root = test_root("concat");
        fs::write(root.join("a.css"), b"body{color:red}").unwrap();
        fs::write(root.join("b.css"), b"body{margin:0}").unwrap();

        fn concat_config(root: &Path, concat: crate::config::ConcatOverride) -> Arc<HttpConfig> {
            Arc::new(HttpConfig {
                sub_filter: Default::default(),
                if_modified_since: Default::default(),
                servers: vec![ServerConfig {
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    fastcgi: Default::default(),
                    server_name: vec![],
                    default_server: false,
                    root: root.to_path_buf(),
                    index: vec!["index.html".into()],
                    locations: vec![LocationConfig {
                        concat,
                        sub_filter: Default::default(),
                        kind: LocationKind::Prefix,
                        fastcgi: Default::default(),
                        regex: None,
                        if_modified_since: None,
                        prefix: "/c".into(),
                        root: None,
                        index: None,
                        etag: None,
                        autoindex: None,
                        error_pages: None,
                        client_max_body_size: None,
                        alias: None,
                        try_files: None,
                        gzip: crate::config::GzipOverride::default(),
                        proxy_pass: None,
                        proxy_timeout: Default::default(),
                        keepalive_timeout: None,
                        client_header_timeout: None,
                        sendfile: None,
                        proxy_intercept_errors: None,
                        resolver: None,
                        resolver_timeout: None,
                        max_ranges: None,
                        next_upstream: None,
                        next_upstream_tries: None,
                        next_upstream_timeout: None,
                    }],
                    etag: false,
                    autoindex: false,
                    error_pages: None,
                    client_max_body_size: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: None,
                    proxy_timeout: Default::default(),
                    ssl: false,
                    reuseport: false,
                    ssl_certificate: None,
                    ssl_certificate_key: None,
                    keepalive_timeout: None,
                    client_header_timeout: None,
                    sendfile: None,
                    proxy_intercept_errors: None,
                    resolver: None,
                    resolver_timeout: None,
                    max_ranges: None,
                    next_upstream: None,
                    next_upstream_tries: None,
                    next_upstream_timeout: None,
                }],
                access_log: None,
                log_formats: Vec::new(),
                error_pages: vec![],
                client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
                gzip: crate::gzip::GzipConfig::default(),
                upstreams: vec![],
                module_kv: Vec::new(),
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: crate::config::DEFAULT_MAX_RANGES,
                next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
                next_upstream_tries: 0,
                next_upstream_timeout: std::time::Duration::ZERO,
            })
        }
        let fetch = |addr: SocketAddr, req: &[u8]| -> Resp {
            let mut s = connect(addr);
            s.write_all(req).unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r)
        };

        // A: merged delivery (delimiter gap + Content-Type from the first file)
        let (jh, handle, addr) = spawn_config(concat_config(
            &root,
            crate::config::ConcatOverride {
                enabled: Some(true),
                files: Some(vec!["/a.css".into(), "/b.css".into()]),
                unique: None,
                delimiter: Some("--".into()),
            },
        ));
        let resp = fetch(
            addr,
            b"GET /c/anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"body{color:red}--body{margin:0}");
        assert_eq!(resp.header("Content-Type"), Some("text/css"));
        assert_eq!(resp.header("Content-Length"), Some("31"), "15 + 2 + 14");
        // Last-Modified present (latest mtime)
        assert!(resp.header("Last-Modified").is_some());
        handle.stop();
        jh.join().unwrap();

        // B: unique dedup (the same file merged only once)
        let (jh, handle, addr) = spawn_config(concat_config(
            &root,
            crate::config::ConcatOverride {
                enabled: Some(true),
                files: Some(vec!["/a.css".into(), "/a.css".into()]),
                unique: Some(true),
                delimiter: None,
            },
        ));
        let resp = fetch(
            addr,
            b"GET /c/x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.body, b"body{color:red}");
        handle.stop();
        jh.join().unwrap();

        // C: unique off → no dedup
        let (jh, handle, addr) = spawn_config(concat_config(
            &root,
            crate::config::ConcatOverride {
                enabled: Some(true),
                files: Some(vec!["/a.css".into(), "/a.css".into()]),
                unique: Some(false),
                delimiter: None,
            },
        ));
        let resp = fetch(
            addr,
            b"GET /c/x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.body, b"body{color:red}body{color:red}");
        handle.stop();
        jh.join().unwrap();

        // D: missing file → 404 (cf. subrequest failure failing the whole request)
        let (jh, handle, addr) = spawn_config(concat_config(
            &root,
            crate::config::ConcatOverride {
                enabled: Some(true),
                files: Some(vec!["/a.css".into(), "/missing.css".into()]),
                unique: None,
                delimiter: None,
            },
        ));
        let resp = fetch(
            addr,
            b"GET /c/x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.status, 404);
        handle.stop();
        jh.join().unwrap();

        // E: concat off → falls back to static serving (/c/anything has no real file → 404)
        let (jh, handle, addr) = spawn_config(concat_config(
            &root,
            crate::config::ConcatOverride {
                enabled: None,
                files: Some(vec!["/a.css".into(), "/b.css".into()]),
                unique: None,
                delimiter: None,
            },
        ));
        let resp = fetch(
            addr,
            b"GET /c/anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(resp.status, 404);
        handle.stop();
        jh.join().unwrap();

        let _ = fs::remove_dir_all(&root);
    }

    // ---- proxy_pass e2e ----

    /// One-shot upstream backend: accept one connection → read the
    /// request (incl. CL body) → send the raw request bytes into the
    /// channel → write the `resp` product → half-close the write
    /// side (mirrors upstream `Connection: close` semantics).
    /// Read one full upstream request (header block + CL body
    /// remainder), returning the raw bytes; EOF → None.
    fn read_upstream_request_opt(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
            if let Some(hs) = head_end {
                let head = String::from_utf8_lossy(&buf[..hs]).into_owned();
                let cl: usize = head
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.split_once(':'))
                    .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                    .map(|(_, v)| v.trim().parse().unwrap_or(0))
                    .next()
                    .unwrap_or(0);
                let mut have = buf.len() - hs;
                while have < cl {
                    let n = stream.read(&mut tmp).ok()?;
                    if n == 0 {
                        return None;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    have += n;
                }
                return Some(buf);
            }
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    }

    fn read_upstream_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        read_upstream_request_opt(stream).expect("backend: unexpected EOF reading request")
    }

    /// Backend connection finish: write the response (lenient — the
    /// peer may already be closed on timeout paths) → half-close the
    /// write side → drain the remainder.
    fn backend_finish(stream: &mut std::net::TcpStream, resp: &[u8]) {
        let _ = stream.write_all(resp);
        let _ = stream.flush();
        // half-closed write end → peer reads EOF (UntilClose framing decision)
        let _ = stream.shutdown(std::net::Shutdown::Write);
        // drain the peer's remainder (non-blocking: short timeout)
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut sink = [0u8; 64];
        while let Ok(n) = stream.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
    }

    /// Backend listener + request-collection channel.
    fn bind_backend() -> (
        std::net::TcpListener,
        std::sync::mpsc::Sender<Vec<u8>>,
        std::sync::mpsc::Receiver<Vec<u8>>,
    ) {
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (tx, rx) = mpsc::channel();
        (listener, tx, rx)
    }

    fn spawn_backend<F: Fn(&[u8]) -> Vec<u8> + Send + 'static>(
        resp: F,
    ) -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (listener, tx, rx) = bind_backend();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let buf = read_upstream_request(&mut stream);
            let _ = tx.send(buf.clone());
            let resp = resp(&buf);
            backend_finish(&mut stream, &resp);
        });
        (addr, rx)
    }

    /// Multi-connection backend: accept `n` connections, serving
    /// each once (for no-pool-reuse / keepalive-disabled scenarios —
    /// a dedicated upstream connection per stream).
    fn spawn_backend_n<F: Fn(&[u8]) -> Vec<u8> + Send + 'static>(resp: F, n: usize) -> SocketAddr {
        let (listener, _tx, _rx) = bind_backend();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..n {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let buf = read_upstream_request(&mut stream);
                let resp = resp(&buf);
                backend_finish(&mut stream, &resp);
            }
        });
        addr
    }

    /// keepalive backend: after accepting one connection, loop
    /// receiving requests **on the same connection** (mirrors real
    /// upstream keepalive semantics — no half-close after the
    /// response). The thread ends when the peer closes (server
    /// stop).
    fn spawn_backend_keepalive(resp: Vec<u8>) -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (listener, tx, rx) = bind_backend();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            while let Some(buf) = read_upstream_request_opt(&mut stream) {
                let _ = tx.send(buf);
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            }
        });
        (addr, rx)
    }

    fn proxy_config(
        server_pp: Option<crate::config::ProxyPassConfig>,
        locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
    ) -> Arc<HttpConfig> {
        proxy_config_up(Vec::new(), server_pp, locs)
    }

    fn proxy_config_up(
        upstreams: Vec<crate::config::UpstreamConfig>,
        server_pp: Option<crate::config::ProxyPassConfig>,
        locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
    ) -> Arc<HttpConfig> {
        proxy_config_inner(None, upstreams, server_pp, locs)
    }

    /// `proxy_config` with an http-level `sub_filter` pair (for the
    /// replacement-vs-streaming gate tests).
    fn proxy_config_sub(
        server_pp: Option<crate::config::ProxyPassConfig>,
        locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
        sub: (String, String),
    ) -> Arc<HttpConfig> {
        proxy_config_inner(
            Some(crate::config::SubFilterOverride {
                subs: Some(vec![sub]),
                ..Default::default()
            }),
            Vec::new(),
            server_pp,
            locs,
        )
    }

    fn proxy_config_inner(
        sub: Option<crate::config::SubFilterOverride>,
        upstreams: Vec<crate::config::UpstreamConfig>,
        server_pp: Option<crate::config::ProxyPassConfig>,
        locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
    ) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: sub.unwrap_or_default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: PathBuf::from("/nonexistent-proxy-test"),
                index: vec!["index.html".into()],
                locations: locs
                    .into_iter()
                    .map(|(prefix, pp)| LocationConfig {
                        concat: Default::default(),
                        sub_filter: Default::default(),
                        kind: LocationKind::Prefix,
                        fastcgi: Default::default(),
                        regex: None,
                        if_modified_since: None,
                        prefix,
                        root: None,
                        index: None,
                        etag: None,
                        autoindex: None,
                        error_pages: None,
                        client_max_body_size: None,
                        alias: None,
                        try_files: None,
                        gzip: crate::config::GzipOverride::default(),
                        proxy_pass: pp,
                        proxy_timeout: Default::default(),
                        keepalive_timeout: None,
                        client_header_timeout: None,
                        sendfile: None,
                        proxy_intercept_errors: None,
                        resolver: None,
                        resolver_timeout: None,
                        max_ranges: None,
                        next_upstream: None,
                        next_upstream_tries: None,
                        next_upstream_timeout: None,
                    })
                    .collect(),
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: server_pp,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams,
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    fn pp(host: &str, port: u16, uri: Option<&str>) -> crate::config::ProxyPassConfig {
        crate::config::ProxyPassConfig {
            host: host.to_string(),
            port,
            uri: uri.map(String::from),
        }
    }

    #[test]
    fn proxy_get_forwards_and_returns() {
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            assert!(req.starts_with(b"GET /hello.txt HTTP/1.1\r\n"), "{:?}", req);
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\n\r\nproxied"
                .to_vec()
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"proxied");
        assert_eq!(resp.header("Content-Type"), Some("text/plain"));
        // framing: CL (not TE)
        assert_eq!(resp.header("Content-Length"), Some("7"));
        assert_eq!(resp.header("Transfer-Encoding"), None);

        // request received upstream: $proxy_host (non-default port → host:port)
        let fwd = backend_rx.recv().unwrap();
        let fwd = String::from_utf8_lossy(&fwd).into_owned();
        assert!(
            fwd.contains(&format!("Host: 127.0.0.1:{}\r\n", backend_addr.port())),
            "{}",
            fwd
        );
        assert!(fwd.contains("Connection: close\r\n"));

        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_pass_variable_uri_expansion() {
        // variable template expansion (cf. the ngx_http_script proxy_pass compiled-segment
        // evaluation): $uri/$request_method/$host/$http_*/$scheme/
        // $remote_addr all forms
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(
                s.starts_with(
                    "GET /p/abc?m=GET&h=example.com&u=curl/8&s=http&r=127.0.0.1 HTTP/1.1\r\n"
                ),
                "{}",
                s
            );
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
        });
        let cfg = proxy_config(
            Some(pp(
                "127.0.0.1",
                backend_addr.port(),
                Some(
                    "/p$uri?m=$request_method&h=$host&u=$http_user_agent&s=$scheme&r=$remote_addr",
                ),
            )),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /abc HTTP/1.1\r\nHost: Example.com\r\nUser-Agent: curl/8\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
        backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_pass_variable_uri_location_tail_not_appended() {
        // cf. the ngx_http_proxy_create_request variables branch: with
        // variables in the proxy_pass template the evaluated URI is used
        // verbatim — the location tail is not appended (a query-carrying
        // template also drops the original args). The demo /var-uri/ shape:
        // query-carrying template + matched location prefix — the tail must
        // not leak into the last query parameter value
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(
                s.starts_with("GET /api/echo?u=/var-uri/x&tag=demo HTTP/1.1\r\n"),
                "{}",
                s
            );
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/var-uri/".to_string(),
                Some(pp(
                    "127.0.0.1",
                    backend_addr.port(),
                    Some("/api/echo?u=$uri&tag=demo"),
                )),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /var-uri/x HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
        backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_pass_variable_uri_args_passthrough() {
        // template without ? passes the original args through — an
        // intentional deviation: nginx's variables branch
        // (ngx_http_proxy_create_request) uses the evaluated URI verbatim
        // and drops the original args; anginx keeps the passthrough (a URI
        // containing ? still truncates the args, cf. the documented
        // proxy_pass semantics)
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(s.starts_with("GET /v/abc?q=1 HTTP/1.1\r\n"), "{}", s);
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
        });
        let cfg = proxy_config(
            Some(pp("127.0.0.1", backend_addr.port(), Some("/v$uri"))),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /abc?q=1 HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_post_body_forwarded() {
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(s.starts_with("POST /upload HTTP/1.1\r\n"), "{}", s);
            assert!(s.contains("Content-Length: 7\r\n"), "{}", s);
            assert!(s.ends_with("\r\n\r\npayload"), "{}", s);
            b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok".to_vec()
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"POST /upload HTTP/1.1\r\nHost: t\r\nContent-Length: 7\r\n\r\npayload")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 201);
        assert_eq!(resp.body, b"ok");
        let _ = backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_host_replacement_and_hop_by_hop_strip() {
        // client headers: Host replaced with $proxy_host; Connection not passed through;
        // normal headers forwarded
        let (backend_addr, backend_rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(
            b"GET /x HTTP/1.1\r\nHost: client.example\r\nX-Custom: v\r\nConnection: keep-alive\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);

        let fwd = backend_rx.recv().unwrap();
        let fwd = String::from_utf8_lossy(&fwd).into_owned();
        // Host replacement
        assert!(
            fwd.contains(&format!("Host: 127.0.0.1:{}\r\n", backend_addr.port())),
            "{}",
            fwd
        );
        assert!(!fwd.contains("client.example"));
        // normal headers forwarded (lowercase casing deviation)
        assert!(fwd.contains("x-custom: v\r\n"), "{}", fwd);
        // Connection: the client's not passed through; the proxy layer rebuilds close
        assert!(fwd.contains("Connection: close\r\n"), "{}", fwd);
        assert!(!fwd.contains("keep-alive"), "{}", fwd);

        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_decodes_chunked_upstream() {
        let (backend_addr, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
                .to_vec()
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /chunked HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        // chunked decode → CL re-framing
        assert_eq!(resp.body, b"hello world");
        assert_eq!(resp.header("Content-Length"), Some("11"));
        assert_eq!(resp.header("Transfer-Encoding"), None);
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_until_close_body() {
        let (backend_addr, _rx) = spawn_backend(|_| {
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nbody-until-close".to_vec()
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /eof HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"body-until-close");
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_head_no_body() {
        // upstream replies a CL header but no body for HEAD (cf. header_only)
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(s.starts_with("HEAD /x HTTP/1.1\r\n"), "{}", s);
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec()
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"HEAD /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 200);
        // CL passed through (cf. nginx: HEAD responses keep the upstream CL); no body
        assert!(headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("content-length") && v == "5"));
        let _ = backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_502_on_connect_refused() {
        // take-then-release port → connect refused
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let cfg = proxy_config(Some(pp("127.0.0.1", dead.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 502);
        handle.stop();
        jh.join().unwrap();
    }

    /// The upstream emits invalid status-line bytes without closing
    /// the connection — streaming validation answers 502
    /// immediately (mirrors the byte-wise state machine: no waiting
    /// for a full LF/EOF; the old whole-line parsing would wait
    /// forever).
    #[test]
    fn proxy_early_invalid_status_line_502() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                // illegal prefix, no LF, keep connection
                let _ = stream.write_all(b"GARBAGE");
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", addr.port(), None)), vec![]);
        let (jh, handle, saddr) = spawn_config(cfg);
        let mut s = connect(saddr);
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 502, "非法状态行字节应即时 502");
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_location_uri_replacement() {
        // location /api/ + proxy_pass http://…/ → prefix replacement
        // (cf. ngx_http_proxy_create_request: plcf->uri + uri[loc_len..])
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(s.starts_with("GET /users HTTP/1.1\r\n"), "{}", s);
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nU".to_vec()
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/api/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), Some("/"))),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /api/users HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"U");
        let _ = backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_server_level_inheritance() {
        // server-level proxy_pass, location unconfigured → inheritance applies
        let (backend_addr, _rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nS".to_vec());
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"S");
        handle.stop();
        jh.join().unwrap();
    }

    /// Async hostname resolution (mirrors ngx_resolver: getaddrinfo
    /// runs on a background thread, the event loop never blocks):
    /// localhost → 127.0.0.1 proxied successfully.
    #[test]
    fn proxy_hostname_async_resolve() {
        let (backend_addr, _rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nH".to_vec());
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("localhost", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"H");
        handle.stop();
        jh.join().unwrap();
    }

    /// Streaming proxy relay (mirrors ngx_http_upstream's copy
    /// delivery): large responses (> one read buffer) go to the
    /// client in chunks with intact content; a subsequent keepalive
    /// request works normally.
    #[test]
    fn proxy_streamed_large_response() {
        let big: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let (backend_addr, _rx) = spawn_backend(move |_req| {
            let mut v =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", big2.len()).into_bytes();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), big.len());
        assert_eq!(resp.body, big, "流式分块内容应完整有序");
        handle.stop();
        jh.join().unwrap();
    }

    /// Status-class retry on the streaming path (cf.
    /// ngx_http_upstream_process_header's test_next at header-parse
    /// completion): a 502 whose body spans multiple reads
    /// (Content-Length > READ_BUF_CAP) starts streaming — the retry
    /// decision must still fire before the body reaches the client.
    /// Group [A: streamed 502, B: small 200] with the http_502 class
    /// enabled → the client gets B's 200.
    #[test]
    fn proxy_streamed_status_retry() {
        let (ba, _rx_a) = spawn_backend(|_| {
            let mut v = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 16384\r\n\r\n".to_vec();
            // body > READ_BUF_CAP (8192) → headers + partial body in the
            // first read batch → the streaming (NeedMore/eligible) path
            v.extend(std::iter::repeat_n(b'x', 16384));
            v
        });
        let (bb, bb_rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
        let grp = crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: ba.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: bb.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: Default::default(),
        };
        let mut cfg = proxy_config_up(
            vec![grp],
            None,
            vec![("/".to_string(), Some(pp("grp", 0, None)))],
        );
        // enable the http_502 status class (the http-level default is
        // error|timeout — nginx's proxy_next_upstream default)
        Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_502;
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(
            resp.status, 200,
            "流式 502 应在响应体送达客户端前重试到下一后端"
        );
        assert_eq!(resp.body, b"ok");
        // the retried request reached backend B
        let fwd = bb_rx.recv().unwrap();
        assert!(fwd.starts_with(b"GET /a HTTP/1.1\r\n"), "{:?}", fwd);
        handle.stop();
        jh.join().unwrap();
    }

    /// Streaming-relay partial-write resubmission must keep the upstream
    /// session alive: dropping it in the partial branch would close the
    /// upstream fd mid-stream and leave the next write CQE panicking on
    /// the session expect (worker crash — the root cause behind the
    /// load-dependent `proxy_streamed_large_response` flake).
    #[test]
    fn proxy_stream_write_partial_keeps_session() {
        let mut server = HttpServer::bind(proxy_config(None, vec![])).unwrap();
        let mut sv = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        let (up_fd, cl_fd) = (sv[0], sv[1]);
        let mut sess = ProxySession::dummy();
        sess.fd = up_fd; // a live upstream fd — the partial branch must not close it
        let mut conn = HttpConn::new(cl_fd, "127.0.0.1:1".parse().unwrap());
        conn.state = ConnState::ProxyStreaming;
        conn.proxy = Some(sess);
        conn.write_buf = vec![0u8; 100];
        let cookie = server.slab.insert(Task::Conn(conn));
        // partial completion: 40 of 100 bytes sent → resubmit the remainder
        server.on_proxy_stream_write(40, cookie);
        assert!(
            unsafe { libc::fcntl(up_fd, libc::F_GETFD) } >= 0,
            "部分写重提交不得关闭上游 fd（会话丢失 → 下一次写 CQE panic）"
        );
    }

    /// Status-class health accounting (cf. ngx_http_upstream_next's free
    /// state): a retried 5xx frees the peer with NGX_PEER_FAILED — it
    /// counts toward max_fails and the exclusion window skips it on the
    /// follow-up request. Group [A: 502, B: 200] + http_502.
    #[test]
    fn proxy_status_retry_5xx_counts_toward_max_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits_a = Arc::new(AtomicUsize::new(0));
        let ha = Arc::clone(&hits_a);
        let ba = spawn_backend_n(
            move |_| {
                ha.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 2\r\n\r\nno".to_vec()
            },
            2,
        );
        let bb = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            2,
        );
        let grp = crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: ba.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: bb.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: Default::default(),
        };
        let mut cfg = proxy_config_up(
            vec![grp],
            None,
            vec![("/".to_string(), Some(pp("grp", 0, None)))],
        );
        Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_502;
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());
        // request 1: A's 502 retried to B → the client gets B's 200
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"ok");
        // request 2: A excluded (fails 1 >= max_fails 1 within the window) →
        // B directly; the pre-fix success-marking left A selectable and the
        // rotation reached it again
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(
            hits_a.load(Ordering::SeqCst),
            1,
            "5xx 重试应计入 max_fails（A 被窗口剔除，不再被选）"
        );
        handle.stop();
        jh.join().unwrap();
    }

    /// 403/404 retries free the peer with NGX_PEER_NEXT — the else branch
    /// keeps the failure count at zero: A stays selectable and the strict
    /// alternation reaches it again on the follow-up request.
    #[test]
    fn proxy_status_retry_403_404_not_counted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits_a = Arc::new(AtomicUsize::new(0));
        let ha = Arc::clone(&hits_a);
        let ba = spawn_backend_n(
            move |_| {
                ha.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\n\r\n404".to_vec()
            },
            2,
        );
        let bb = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            2,
        );
        let grp = crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: ba.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: bb.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: Default::default(),
        };
        let mut cfg = proxy_config_up(
            vec![grp],
            None,
            vec![("/".to_string(), Some(pp("grp", 0, None)))],
        );
        Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_404;
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());
        for _ in 0..2 {
            s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
            let resp = read_message(&mut r);
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, b"ok");
        }
        assert_eq!(
            hits_a.load(Ordering::SeqCst),
            2,
            "404 重试不应计入失败（A 保持可选，轮询再次到达）"
        );
        handle.stop();
        jh.join().unwrap();
    }

    /// mark_success conditional reset (cf. the free_round_robin else
    /// branch `if (peer->accessed < peer->checked) peer->fails = 0`): the
    /// reset applies on a post-expiry re-selection; a within-window
    /// success (selectable because fails < max_fails) keeps the
    /// accumulated fails.
    #[test]
    fn proxy_mark_success_conditional_reset() {
        let grp = crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: 1,
                    weight: 1,
                    max_fails: 2,
                    fail_timeout: std::time::Duration::from_secs(1),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: 2,
                    weight: 1,
                    max_fails: 2,
                    fail_timeout: std::time::Duration::from_secs(1),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: Default::default(),
        };
        let mut server = HttpServer::bind(proxy_config_up(vec![grp], None, vec![])).unwrap();
        let mut sess = ProxySession::dummy();
        sess.meta.upstream_idx = Some(0);
        sess.meta.server_idx = Some(0);
        // within-window success: the accumulated fails stay
        server.peer_health[0][0].fails = 1;
        server.peer_health[0][0].down_since = Some(std::time::Instant::now());
        server.proxy_mark_success(&sess);
        assert_eq!(
            server.peer_health[0][0].fails, 1,
            "窗口内成功不应清零 fails（对照 accessed == checked）"
        );
        // post-expiry re-selection success: the reset applies
        server.peer_health[0][0].fails = 1;
        server.peer_health[0][0].down_since = Some(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(2))
                .expect("系统运行时间应大于 2 秒"),
        );
        server.proxy_mark_success(&sess);
        assert_eq!(
            server.peer_health[0][0].fails, 0,
            "窗口过期后的成功应清零 fails（对照 accessed < checked）"
        );
    }

    /// Connection failures count even when no retry follows (cf.
    /// ngx_http_upstream_next: free(NGX_PEER_FAILED) runs before the
    /// budget/flag checks): with `proxy_next_upstream off` the connect
    /// failure to A still marks it — the third request skips A (the
    /// pre-fix gate-internal marking left it selectable).
    #[test]
    fn proxy_connect_failure_counts_with_retry_off() {
        // unreachable port (bind then discard — connection refused)
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let alive = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            2,
        );
        let grp = crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: dead,
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: alive.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: Default::default(),
        };
        let mut cfg = proxy_config_up(
            vec![grp],
            None,
            vec![("/".to_string(), Some(pp("grp", 0, None)))],
        );
        // proxy_next_upstream off — retries disabled, failures still count
        Arc::get_mut(&mut cfg).unwrap().next_upstream = 0;
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());
        // request 1: A refused → off → no retry → 502 (A counts the failure)
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 502);
        // request 2: A excluded → B → 200
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        // request 3: A still excluded → B → 200 (the pre-fix code reached A
        // again by alternation → 502)
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp3 = read_message(&mut r);
        assert_eq!(resp3.status, 200, "off 时连接失败仍应计入 max_fails");
        handle.stop();
        jh.join().unwrap();
    }

    /// 429 status-class retry (cf. the ngx_http_upstream_next_errors
    /// `{429}` entry): with the http_429 flag the retried 429 counts
    /// toward max_fails like any other non-403/404 class (the free
    /// state is NGX_PEER_FAILED)
    #[test]
    fn proxy_status_retry_429_counts_toward_max_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits_a = Arc::new(AtomicUsize::new(0));
        let ha = Arc::clone(&hits_a);
        let ba = spawn_backend_n(
            move |_| {
                ha.fetch_add(1, Ordering::SeqCst);
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 3\r\n\r\n429".to_vec()
            },
            2,
        );
        let bb = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            2,
        );
        let grp = |port_a: u16, port_b: u16| crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: port_a,
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: port_b,
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: Default::default(),
        };
        let mut cfg = proxy_config_up(
            vec![grp(ba.port(), bb.port())],
            None,
            vec![("/".to_string(), Some(pp("grp", 0, None)))],
        );
        Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_429;
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());
        // request 1: A's 429 retried to B → the client gets B's 200
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"ok");
        // request 2: A excluded (the retried 429 counted) → B directly
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(
            hits_a.load(Ordering::SeqCst),
            1,
            "429 重试应计入 max_fails（A 被窗口剔除）"
        );
        handle.stop();
        jh.join().unwrap();
    }

    /// DnsCache round-robin + TTL (mirrors ngx_resolver cache
    /// semantics).
    #[test]
    fn dns_cache_rotation_and_ttl() {
        let mut c = DnsCache::new();
        let a1: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let a2: SocketAddr = "127.0.0.2:80".parse().unwrap();
        // missing → None
        assert!(c.pick("nope").is_none());
        // multi-address rotation
        c.insert("h.example", vec![a1, a2], None);
        let (s1, n1) = c.pick("h.example").expect("命中");
        let (s2, _n2) = c.pick("h.example").expect("命中");
        let (s3, _n3) = c.pick("h.example").expect("命中");
        assert_eq!(n1, 2, "地址数 = peer_tries 预算");
        assert_ne!(s1, s2, "轮询应交替");
        assert_eq!(s3, s1, "第三拍回到首地址（模轮转）");
        // single address → always the same
        let mut c2 = DnsCache::new();
        c2.insert("one", vec![a1], None);
        assert_eq!(c2.pick("one").unwrap().0, a1);
        assert_eq!(c2.pick("one").unwrap().0, a1);
        // TTL expired → cleared (None) — per-entry TTL (valid=/response TTL)
        let mut expired = DnsCache::new();
        expired.insert("x", vec![a1], Some(std::time::Duration::ZERO));
        assert!(expired.pick("x").is_none(), "TTL 0 → 立即过期");
        // empty list not cached
        let mut c3 = DnsCache::new();
        c3.insert("empty", vec![], None);
        assert!(c3.pick("empty").is_none());
    }

    /// Per-listener default-server selection (mirrors ngx_http.c
    /// 1305-1317's default_server flag): the flag outranks
    /// declaration order; no flag → first declared; :0 ephemeral
    /// listeners are independent.
    #[test]
    fn default_server_idx_flag_preference() {
        fn sc(listen: &str, flagged: bool) -> crate::config::ServerConfig {
            crate::config::ServerConfig {
                listen: listen.parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: flagged,
                root: Default::default(),
                index: vec![],
                locations: vec![],
                etag: false,
                if_modified_since: Default::default(),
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
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                sub_filter: Default::default(),
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        }
        // no flag → first in declaration order
        let servers = vec![
            sc("127.0.0.1:80", false),
            sc("127.0.0.1:80", false),
            sc("127.0.0.2:80", false),
        ];
        assert_eq!(compute_default_server_idx(&servers), vec![0, 2]);
        // flagged server (second declaration) replaces the declaration-order default
        let servers = vec![
            sc("127.0.0.1:80", false),
            sc("127.0.0.1:80", true),
            sc("127.0.0.2:80", false),
        ];
        assert_eq!(compute_default_server_idx(&servers), vec![1, 2]);
        // flag on the first declaration → unchanged
        let servers = vec![sc("127.0.0.1:80", true), sc("127.0.0.1:80", false)];
        assert_eq!(compute_default_server_idx(&servers), vec![0]);
        // :0 ephemeral → independent slot per declaration
        let servers = vec![sc("127.0.0.1:0", false), sc("127.0.0.1:0", true)];
        assert_eq!(compute_default_server_idx(&servers), vec![0, 1]);
    }

    /// Listener-group computation (the bind dedup rule shared with
    /// compute_default_server_idx: `:0` declarations are independent;
    /// equal non-zero addresses share one slot — group order aligns
    /// with the listener order).
    #[test]
    fn listener_groups_follow_bind_dedup_rule() {
        fn sc(listen: &str) -> crate::config::ServerConfig {
            crate::config::ServerConfig {
                listen: listen.parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: Default::default(),
                index: vec![],
                locations: vec![],
                etag: false,
                if_modified_since: Default::default(),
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
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                sub_filter: Default::default(),
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        }
        let servers = vec![
            sc("127.0.0.1:0"),
            sc("127.0.0.1:8080"),
            sc("127.0.0.1:8080"),
            sc("127.0.0.2:8080"),
            sc("127.0.0.1:0"),
            sc("127.0.0.1:8080"),
        ];
        assert_eq!(
            compute_listener_groups(&servers),
            vec![vec![0], vec![1, 2, 5], vec![3], vec![4]]
        );
    }

    /// peer_excluded exclusion decision (mirrors get_peer: down is
    /// always excluded; fails >= max_fails within the window
    /// excludes; window expiry recovers).
    #[test]
    fn peer_excluded_window_semantics() {
        use crate::config::UpstreamServer;
        let srv = UpstreamServer {
            host: "h".into(),
            port: 1,
            weight: 1,
            max_fails: 2,
            fail_timeout: std::time::Duration::from_secs(10),
            down: false,
        };
        // no failure record → selected
        assert!(!peer_excluded(&PeerHealth::default(), &srv));
        // fails < max_fails → selected
        let h = PeerHealth {
            fails: 1,
            down_since: Some(std::time::Instant::now()),
        };
        assert!(!peer_excluded(&h, &srv));
        // fails >= max_fails and within the window → excluded
        let h = PeerHealth {
            fails: 2,
            down_since: Some(std::time::Instant::now()),
        };
        assert!(peer_excluded(&h, &srv));
        // window expired (checked earlier than fail_timeout) → restored
        let old = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(20))
            .unwrap();
        let h = PeerHealth {
            fails: 2,
            down_since: Some(old),
        };
        assert!(!peer_excluded(&h, &srv));
        // down flag always excluded (even without failures)
        let srv_down = UpstreamServer {
            down: true,
            ..srv.clone()
        };
        assert!(peer_excluded(&PeerHealth::default(), &srv_down));
    }

    /// ip_hash stickiness (mirrors
    /// ngx_http_upstream_ip_hash_module: same client-address hash →
    /// constant peer): three requests from one address all reach the
    /// same backend.
    #[test]
    fn upstream_ip_hash_stickiness() {
        let alg_grp = |port_a: u16, port_b: u16| crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: port_a,
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: port_b,
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                },
            ],
            keepalive: 0,
            algorithm: crate::config::UpstreamAlgorithm::IpHash,
        };
        // two backends answer with distinguishable bytes ('A'/'B') — sticky → three requests same byte
        let ba = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nA".to_vec(),
            3,
        );
        let bb = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nB".to_vec(),
            3,
        );
        let cfg = proxy_config_up(
            vec![alg_grp(ba.port(), bb.port())],
            None,
            vec![("/".to_string(), Some(pp("grp", 0, None)))],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = TcpStream::connect(addr).unwrap();
        let mut first = None;
        for _ in 0..3 {
            s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let resp = read_message(&mut r);
            assert_eq!(resp.status, 200);
            match &first {
                None => first = Some(resp.body),
                Some(f) => assert_eq!(&resp.body, f, "同客户端应粘性同后端"),
            }
        }
        handle.stop();
        jh.join().unwrap();
    }

    /// fnv1a determinism (the scheduling hash base function — same
    /// input, same output).
    #[test]
    fn fnv1a_deterministic() {
        let a = HttpServer::fnv1a(b"127.0.0.1");
        let b = HttpServer::fnv1a(b"127.0.0.1");
        assert_eq!(a, b);
        assert_ne!(a, HttpServer::fnv1a(b"127.0.0.2"));
        // known vector: FNV-1a 32("a") = 0xE40C292C (well-known test vector)
        assert_eq!(HttpServer::fnv1a(b"a"), 0xE40C292C);
    }

    /// upstream down-flag exclusion (mirrors get_peer's peer->down
    /// branch): group [A down, B alive] → all requests reach B; A's
    /// port being unreachable is also never selected.
    #[test]
    fn upstream_down_flag_excluded() {
        // unreachable port (bind then discard — connection refused)
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let alive = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            2,
        );
        let cfg = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: PathBuf::from("/nonexistent-proxy-test"),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::Prefix,
                    fastcgi: Default::default(),
                    regex: None,
                    if_modified_since: None,
                    prefix: "/".to_string(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    alias: None,
                    try_files: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: Some(pp("grp", 0, None)),
                    proxy_timeout: Default::default(),
                    keepalive_timeout: None,
                    client_header_timeout: None,
                    sendfile: None,
                    proxy_intercept_errors: None,
                    resolver: None,
                    resolver_timeout: None,
                    max_ranges: None,
                    next_upstream: None,
                    next_upstream_tries: None,
                    next_upstream_timeout: None,
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![crate::config::UpstreamConfig {
                name: "grp".into(),
                servers: vec![
                    crate::config::UpstreamServer {
                        host: "127.0.0.1".into(),
                        port: dead,
                        weight: 1,
                        max_fails: 1,
                        fail_timeout: std::time::Duration::from_secs(10),
                        down: true, // always excluded
                    },
                    crate::config::UpstreamServer {
                        host: "127.0.0.1".into(),
                        port: alive.port(),
                        weight: 1,
                        max_fails: 1,
                        fail_timeout: std::time::Duration::from_secs(10),
                        down: false,
                    },
                ],
                keepalive: 0,
                algorithm: Default::default(),
            }],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = TcpStream::connect(addr).unwrap();
        // both requests reach live B (down A never selected — no retry delay)
        for _ in 0..2 {
            s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let resp = read_message(&mut r);
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, b"ok");
        }
        handle.stop();
        jh.join().unwrap();
    }

    /// Hostname proxying (DNS cache + multi-address round-robin +
    /// address-level failover): proxy_pass http://localhost — when
    /// the resolution includes ::1 (not listening), connect fails →
    /// the retry round-robins to 127.0.0.1 (mirrors the round_robin
    /// naddrs peer budget); the second request takes the
    /// cache-hit direct path.
    #[test]
    fn proxy_hostname_dns_cache_failover() {
        // two-connection backend (spawn_backend is one-shot accept — literal hosts have
        // no upstream pool; each request opens a new upstream connection; the thread exit closes the listener)
        let backend_addr = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            2,
        );
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("localhost", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());
        // request 1 (first resolution: async job → cache → rotation/failover)
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200, "localhost 解析应可达（含 ::1 失败切换）");
        assert_eq!(resp1.body, b"ok");
        // request 2 (cache-hit direct path)
        s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"ok");
        handle.stop();
        jh.join().unwrap();
    }

    /// ≥300 status streaming pass-through (mirrors the
    /// ngx_http_upstream copy loop ignoring status codes;
    /// proxy_intercept_errors defaults off — upstream error bodies
    /// pass through): a 302 with a large CL body takes the streaming
    /// path (body > READ_BUF_CAP forces multiple reads).
    #[test]
    fn proxy_status_ge300_streamed() {
        let body_len = 20_000;
        let body_len2 = body_len;
        let (backend_addr, _rx) = spawn_backend(move |_| {
            let mut v = format!(
                "HTTP/1.1 302 Found\r\nLocation: /dst\r\nContent-Length: {}\r\n\r\n",
                body_len2
            )
            .into_bytes();
            v.extend_from_slice(&vec![b'r'; body_len2]);
            v
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 302);
        assert_eq!(resp.header("Location"), Some("/dst"));
        assert_eq!(resp.body.len(), body_len);
        assert!(resp.body.iter().all(|&b| b == b'r'));
        handle.stop();
        jh.join().unwrap();
    }

    /// Streaming chunked upstream (mirrors ngx_http_upstream
    /// chunked + client chunked re-encoding): incremental decode →
    /// chunked direct delivery, content intact.
    #[test]
    fn proxy_streamed_chunked_upstream() {
        // 100KiB upstream chunked response in 16 chunks
        let big: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let (backend_addr, _rx) = spawn_backend(move |_req| {
            let mut v = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for chunk in big2.chunks(6250) {
                v.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                v.extend_from_slice(chunk);
                v.extend_from_slice(b"\r\n");
            }
            v.extend_from_slice(b"0\r\n\r\n");
            v
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert!(resp
            .headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked")));
        assert_eq!(resp.body.len(), big.len());
        assert_eq!(resp.body, big, "chunked 上游流式重编码内容应完整");
        handle.stop();
        jh.join().unwrap();
    }

    /// Streaming UntilClose upstream (large body across reads): EOF
    /// delimiting → client chunked (mirrors ngx_http_chunked_filter),
    /// content intact.
    #[test]
    fn proxy_streamed_until_close_large() {
        let big: Vec<u8> = (0..100_000).map(|i| (i % 199) as u8).collect();
        let big2 = big.clone();
        let (backend_addr, _rx) = spawn_backend(move |_req| {
            let mut v = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), big.len());
        assert_eq!(resp.body, big, "UntilClose 流式内容应完整");
        handle.stop();
        jh.join().unwrap();
    }

    /// An active sub_filter forces the buffered path on a
    /// streaming-eligible proxy response (the relay bypasses the
    /// response-filter chain that performs the replacement): the
    /// substitution applies to the whole body.
    #[test]
    fn proxy_streamed_sub_filter_buffered() {
        // 200k body of 'a' — over READ_BUF_CAP the upstream body spans
        // multiple reads (the streaming-eligible shape)
        let big: Vec<u8> = std::iter::repeat_n(b'a', 200_000).collect();
        let big2 = big.clone();
        let (backend_addr, _rx) = spawn_backend(move |_req| {
            let mut v = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
                big2.len()
            )
            .into_bytes();
            v.extend_from_slice(&big2);
            v
        });
        let cfg = proxy_config_sub(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
            // sub ("aaa" → "b"): once → the body shortens by 2
            ("aaa".to_string(), "b".to_string()),
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.body.len(),
            200_000 - 2,
            "替换后体长应为 199998（aaa→b 缩短 2）"
        );
        assert_eq!(&resp.body[..1], b"b", "替换应已应用（首处 aaa → b）");
        assert!(
            resp.body[1..].iter().all(|&b| b == b'a'),
            "其余字节应保持原样（once 语义）"
        );
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn rr_weighted_round_robin_nginx_algorithm() {
        use crate::config::UpstreamServer;
        let srv = |w| UpstreamServer {
            host: "h".into(),
            port: 1,
            weight: w,
            max_fails: 1,
            fail_timeout: std::time::Duration::from_secs(10),
            down: false,
        };
        // equal weight → strict alternation (keeping the original modulo rotation behavior)
        let w2 = [1u32, 1];
        let mut st = RrGroup::new(&[srv(1), srv(1)]);
        let seq: Vec<usize> = (0..6).map(|_| rr_pick(&w2, &mut st)).collect();
        assert_eq!(seq, vec![0, 1, 0, 1, 0, 1]);

        // weight 2:1 → A takes 2 within 3 cycles (nginx weighted round-robin distribution)
        let w21 = [2u32, 1];
        let mut st = RrGroup::new(&[srv(2), srv(1)]);
        let picks: Vec<usize> = (0..12).map(|_| rr_pick(&w21, &mut st)).collect();
        let a = picks.iter().filter(|&&i| i == 0).count();
        let b = picks.iter().filter(|&&i| i == 1).count();
        assert_eq!((a, b), (8, 4), "picks: {:?}", picks);

        // three servers 1:1:2 → shares proportional to weights
        let w = [1u32, 1, 2];
        let mut st = RrGroup::new(&[srv(1), srv(1), srv(2)]);
        let picks: Vec<usize> = (0..40).map(|_| rr_pick(&w, &mut st)).collect();
        let c = [0, 1, 2].map(|k| picks.iter().filter(|&&i| i == k).count());
        assert_eq!(c, [10, 10, 20], "counts: {:?}", c);
    }

    #[test]
    fn proxy_upstream_round_robin() {
        // two-backend group (equal-weight weighted round-robin = alternation): request 1 → A, request 2 → B;
        // same-connection keepalive reuse check
        let (addr_a, rx_a) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nA".to_vec());
        let (addr_b, rx_b) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nB".to_vec());
        let cfg = proxy_config_up(
            vec![crate::config::UpstreamConfig {
                name: "grp".into(),
                servers: vec![
                    crate::config::UpstreamServer {
                        host: "127.0.0.1".into(),
                        port: addr_a.port(),
                        weight: 1,
                        max_fails: 1,
                        fail_timeout: std::time::Duration::from_secs(10),
                        down: false,
                    },
                    crate::config::UpstreamServer {
                        host: "127.0.0.1".into(),
                        port: addr_b.port(),
                        weight: 1,
                        max_fails: 1,
                        fail_timeout: std::time::Duration::from_secs(10),
                        down: false,
                    },
                ],
                keepalive: 0,
                algorithm: Default::default(),
            }],
            Some(pp("grp", 80, None)),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());

        // request 1 → servers[0] (A)
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"A");
        // request 2 → servers[1] (B) — same-connection keepalive
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.body, b"B");

        // Host header = upstream group name (cf. set_vars(&url): URL host as-is)
        let fwd_a = String::from_utf8_lossy(&rx_a.recv().unwrap()).into_owned();
        assert!(fwd_a.contains("Host: grp\r\n"), "期望组名 Host: {}", fwd_a);
        let _ = rx_b.recv().unwrap();

        handle.stop();
        jh.join().unwrap();
    }

    /// server_name Host-routing e2e (mirrors
    /// ngx_http_find_virtual_server): exact hit / leading wildcard /
    /// default server (the first one). Single-listener sharing
    /// (multi-listener scenarios are covered by the dedicated test
    /// below).
    #[test]
    fn server_name_host_routing() {
        let root_a = test_root("srv_exact");
        let root_w = test_root("srv_wild");
        let root_d = test_root("srv_default");
        fs::write(root_a.join("who.txt"), b"EXACT").unwrap();
        fs::write(root_w.join("who.txt"), b"WILD").unwrap();
        fs::write(root_d.join("who.txt"), b"DEFAULT").unwrap();
        // shared listener: every server declares the pre-bound address —
        // one listener group (a `:0` declaration per server would split
        // them onto independent listeners)
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.addr;
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: addr,
            fastcgi: Default::default(),
            server_name: names.iter().map(|s| s.to_string()).collect(),
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        // default server = first (no server_name)
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![
                srv(&[], &root_d),
                srv(&["exact.test"], &root_a),
                srv(&["*.wild.test"], &root_w),
            ],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_with_listener(config, listener);

        let get = |host: &str| -> Vec<u8> {
            let mut s = connect(addr);
            let req = format!("GET /who.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r).body
        };

        assert_eq!(get("exact.test"), b"EXACT", "精确命中");
        assert_eq!(get("EXACT.TEST"), b"EXACT", "大小写不敏感");
        assert_eq!(get("x.wild.test"), b"WILD", "前导通配子域");
        assert_eq!(get("wild.test"), b"WILD", "前导通配本体");
        assert_eq!(get("other.test"), b"DEFAULT", "未匹配 → 默认 server");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_w);
        let _ = fs::remove_dir_all(&root_d);
    }

    /// Multi-listener e2e (mirrors the ngx_open_listening_sockets
    /// array): two distinct listen addresses each serve their own
    /// server root; same-address servers are deduplicated onto a
    /// shared socket (Host routing distinguishes them — previous
    /// test).
    #[test]
    fn multi_listener_bind_and_serve() {
        let root_a = test_root("ml_a");
        let root_b = test_root("ml_b");
        fs::write(root_a.join("who.txt"), b"A").unwrap();
        fs::write(root_b.join("who.txt"), b"B").unwrap();
        let srv = |root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
            fastcgi: Default::default(),
            server_name: vec![],
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![srv(&root_a), srv(&root_b)],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let mut server = HttpServer::bind(config).unwrap();
        let addrs = server.local_addrs();
        assert_eq!(addrs.len(), 2, "两个去重 listen 地址");
        assert_ne!(addrs[0], addrs[1]);
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });
        for (addr, expect) in [(addrs[0], b"A"), (addrs[1], b"B")] {
            let mut s = connect(addr);
            s.write_all(b"GET /who.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s);
            let resp = read_message(&mut r);
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, expect, "listener {:?} root 错误", addr);
        }
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    /// Cross-listener Host matching is scoped (cf. ngx_http_find_virtual_server
    /// searching `hc->addr_conf->virtual_names`): a Host naming another
    /// listener's server must not capture this connection — it falls back
    /// to this listener's default server.
    #[test]
    fn cross_listener_host_scoped() {
        let root_p = test_root("xhost_p");
        let root_q = test_root("xhost_q");
        fs::write(root_p.join("who.txt"), b"P-body").unwrap();
        fs::write(root_q.join("who.txt"), b"Q-body").unwrap();
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
            fastcgi: Default::default(),
            server_name: names.iter().map(|s| s.to_string()).collect(),
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![srv(&["p.host"], &root_p), srv(&[], &root_q)],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let mut server = HttpServer::bind(config).unwrap();
        let addrs = server.local_addrs();
        assert_eq!(addrs.len(), 2, "两个独立 :0 监听器");
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });

        let get = |addr: SocketAddr, host: &str| -> Vec<u8> {
            let mut s = connect(addr);
            let req = format!("GET /who.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r).body
        };

        // same listener: name routing works; miss → listener default
        assert_eq!(get(addrs[0], "p.host"), b"P-body", "同监听器 Host 路由");
        assert_eq!(get(addrs[0], "q.host"), b"P-body", "未匹配 → 监听器默认");
        // cross-listener: p.host names listener 0's server — listener 1
        // must not serve it (scoped virtual-name matching)
        assert_eq!(get(addrs[1], "p.host"), b"Q-body", "跨监听器 Host 不应劫持");
        assert_eq!(get(addrs[1], "x.test"), b"Q-body", "跨监听器未匹配 → 默认");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_p);
        let _ = fs::remove_dir_all(&root_q);
    }

    /// Host with a port matches the named server (cf. ngx_http_validate_host's
    /// colon truncation — browsers/curl send `Host: name:port` on every
    /// non-default port).
    #[test]
    fn host_with_port_matches_named_server() {
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.addr;
        let root_p = test_root("hport_p");
        let root_q = test_root("hport_q");
        fs::write(root_p.join("who.txt"), b"P-body").unwrap();
        fs::write(root_q.join("who.txt"), b"Q-body").unwrap();
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: addr,
            fastcgi: Default::default(),
            server_name: names.iter().map(|s| s.to_string()).collect(),
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![srv(&[], &root_q), srv(&["p.host"], &root_p)],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_with_listener(config, listener);
        let get = |host: &str| -> Vec<u8> {
            let mut s = connect(addr);
            let req = format!("GET /who.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let mut r = BufReader::new(s);
            read_message(&mut r).body
        };
        let with_port = format!("p.host:{}", addr.port());
        assert_eq!(get(&with_port), b"P-body", "带端口 Host 应匹配命名 server");
        assert_eq!(get("p.host"), b"P-body", "无端口 Host 同样匹配");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_p);
        let _ = fs::remove_dir_all(&root_q);
    }

    // ---- chunked request body e2e ----

    #[test]
    fn chunked_request_static_discarded() {
        // TE: chunked request body (fragmented writes trigger the Continue path) → static discards
        let root = test_root("chunked_static");
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        s.flush().unwrap();
        // headers arrive first (Continue path), body later (completion path)
        s.write_all(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chunked_request_proxy_decoded_forwarded() {
        // proxy scenario: forwarded by CL after chunked decode (cf.
        // the proxy_request_buffering default-on semantics)
        let (backend_addr, backend_rx) = spawn_backend(|req| {
            let s = String::from_utf8_lossy(req).into_owned();
            assert!(s.contains("Content-Length: 10\r\n"), "期望解码后 CL: {}", s);
            assert!(!s.contains("transfer-encoding"), "TE 不透传: {}", s);
            assert!(s.ends_with("\r\n\r\nhelloworld"), "{}", s);
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
        });
        let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        s.write_all(
            b"POST /up HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n5\r\nworld\r\n0\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
        let _ = backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn chunked_request_malformed_400() {
        let root = test_root("chunked_bad");
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        // first chunk size line illegal (non-hex)
        // first chunk size line illegal (non-hex); GET (method validation precedes the body phase)
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\nxyz\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 400);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chunked_request_too_large_413() {
        // client_max_body_size exceeded (approximated by raw accumulated length)
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: PathBuf::from("/nonexistent"),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: Some(4),
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        // decoded total 10 bytes > limit 4 → 413 (the limit applies to
        // the decoded body, cf. the nginx per-chunk check); GET (method
        // validation precedes the body phase)
        s.write_all(
            b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\na\r\n0123456789\r\n0\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 413);
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn chunked_request_at_limit_ok() {
        // decoded total exactly filling client_max_body_size (default
        // 1m) is accepted — the raw chunk-framed buffer runs past the
        // limit by the framing overhead, which must not count (cf. the
        // nginx per-chunk decoded check; the raw-based accounting once
        // rejected this shape with 413)
        let root = test_root("chunked-limit");
        let config = test_config(&root);
        let (jh, handle, addr) = spawn_config(config);
        let mut body = Vec::new();
        let unit = 65536usize; // 16 chunks of 64KiB → decoded exactly 1MiB
        for _ in 0..(1048576 / unit) {
            body.extend_from_slice(format!("{:x}\r\n", unit).as_bytes());
            body.extend_from_slice(&vec![b'z'; unit]);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"0\r\n\r\n");
        let mut s = connect(addr);
        let mut req = b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        req.extend_from_slice(&body);
        s.write_all(&req).unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_ne!(
            resp.status, 413,
            "decoded == limit must pass the body phase"
        );
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- fastcgi module pipeline tests (fake responder — a protocol
    // mirror of php-fpm; cf. ngx_http_fastcgi_module) ----

    /// Responder reply stream: STDOUT chunks (each padded) + END_REQUEST.
    fn fpm_response(chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for c in chunks {
            let pad = crate::fastcgi::padding_for(c.len());
            crate::fastcgi::write_record_header(
                &mut out,
                crate::fastcgi::FCGI_STDOUT,
                c.len(),
                pad,
            );
            out.extend_from_slice(c);
            out.extend_from_slice(&vec![0u8; pad]);
        }
        // END_REQUEST: app_status 0 + protocol_status COMPLETE
        crate::fastcgi::write_record_header(&mut out, crate::fastcgi::FCGI_END_REQUEST, 8, 0);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.push(0);
        out.extend_from_slice(&[0u8; 3]);
        out
    }

    /// Decode a PARAMS blob (name/value length-prefixed pairs).
    fn decode_params(blob: &[u8]) -> Vec<(String, String)> {
        let read_len = |b: &[u8], i: usize| -> (usize, usize) {
            if b[i] < 128 {
                (b[i] as usize, i + 1)
            } else {
                (
                    ((b[i] as usize & 0x7f) << 24)
                        | ((b[i + 1] as usize) << 16)
                        | ((b[i + 2] as usize) << 8)
                        | b[i + 3] as usize,
                    i + 4,
                )
            }
        };
        let mut out = Vec::new();
        let mut i = 0;
        while i < blob.len() {
            let (nl, i1) = read_len(blob, i);
            let (vl, i2) = read_len(blob, i1);
            out.push((
                String::from_utf8_lossy(&blob[i2..i2 + nl]).into_owned(),
                String::from_utf8_lossy(&blob[i2 + nl..i2 + nl + vl]).into_owned(),
            ));
            i = i2 + nl + vl;
        }
        out
    }

    /// What the fake responder captured from one request.
    #[derive(Default, Clone)]
    struct FpmCapture {
        params: Vec<(String, String)>,
        body: Vec<u8>,
    }

    /// Spawn the fake responder: accepts one connection, reads the
    /// request opening (PARAMS accumulation + STDIN until the empty
    /// terminator), records the capture, and replies with the canned
    /// response stream. `close_silent` accepts and drops the connection
    /// without replying (the premature-close scenario).
    fn spawn_fake_fpm(
        response: Vec<u8>,
        close_silent: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Option<FpmCapture>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let capture: Arc<std::sync::Mutex<Option<FpmCapture>>> = Arc::new(Mutex::new(None));
        let cap = capture.clone();
        let h = std::thread::spawn(move || {
            let (mut stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(_) => return,
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            if close_silent {
                drop(stream);
                return;
            }
            let mut params_blob: Vec<u8> = Vec::new();
            let mut body: Vec<u8> = Vec::new();
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 65536];
            let mut done = false;
            while !done {
                let n = match stream.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                // consume complete records (header → content → padding)
                loop {
                    if buf.len() < 8 {
                        break;
                    }
                    let len = ((buf[4] as usize) << 8) | buf[5] as usize;
                    let pad = buf[6] as usize;
                    if buf.len() < 8 + len + pad {
                        break;
                    }
                    let rtype = buf[1];
                    let payload = buf[8..8 + len].to_vec();
                    buf.drain(..8 + len + pad);
                    match rtype {
                        crate::fastcgi::FCGI_PARAMS => params_blob.extend_from_slice(&payload),
                        crate::fastcgi::FCGI_STDIN => {
                            if payload.is_empty() {
                                done = true; // the empty STDIN terminates the body
                            } else {
                                body.extend_from_slice(&payload);
                            }
                        }
                        _ => {}
                    }
                }
            }
            *cap.lock().unwrap() = Some(FpmCapture {
                params: decode_params(&params_blob),
                body,
            });
            let _ = stream.write_all(&response);
            let _ = stream.flush();
            drop(stream);
        });
        (addr, capture, h)
    }

    /// Read one FastCGI request opening from a stream (records until
    /// the empty STDIN terminator). Returns `Ok(false)` on EOF (the
    /// peer closed the connection).
    fn read_fastcgi_request(stream: &mut TcpStream) -> std::io::Result<bool> {
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 65536];
        loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Ok(false); // EOF — the peer closed
            }
            buf.extend_from_slice(&tmp[..n]);
            // consume complete records; the empty STDIN terminates the request
            loop {
                if buf.len() < 8 {
                    break;
                }
                let rtype = buf[1];
                let len = ((buf[4] as usize) << 8) | buf[5] as usize;
                let pad = buf[6] as usize;
                if buf.len() < 8 + len + pad {
                    break;
                }
                buf.drain(..8 + len + pad);
                if rtype == crate::fastcgi::FCGI_STDIN && len == 0 {
                    return Ok(true);
                }
            }
        }
    }

    /// Spawn a keep-alive-aware fake responder (cf. php-fpm under
    /// FCGI_KEEP_CONN): accepts connections in a loop — counting each —
    /// and, per connection, serves successive FastCGI requests until
    /// the peer closes. The counters let a test assert whether anginx
    /// reused one pooled connection or opened a fresh one per request.
    /// `stop` (set by the test) ends the accept loop.
    fn spawn_keepalive_fpm(
        response: Vec<u8>,
    ) -> (
        SocketAddr,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // non-blocking accept: the loop polls the stop flag between
        // accepts (TcpListener has no accept timeout in std)
        listener.set_nonblocking(true).unwrap();
        let conns = Arc::new(AtomicUsize::new(0));
        let reqs = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (c2, r2, s2) = (conns.clone(), reqs.clone(), stop.clone());
        let h = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::WouldBlock {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            continue;
                        }
                        break; // listener closed / real error
                    }
                };
                c2.fetch_add(1, Ordering::Relaxed);
                // accept may inherit the listener's non-blocking flag —
                // force a blocking stream with a read timeout so the serve
                // loop waits for the next request (and notices EOF when
                // anginx closes the connection)
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                // serve successive requests on this connection until the
                // peer closes (EOF) — keeping it open between requests is
                // exactly what FCGI_KEEP_CONN asks of the responder
                loop {
                    match read_fastcgi_request(&mut stream) {
                        Ok(true) => {
                            r2.fetch_add(1, Ordering::Relaxed);
                            if stream.write_all(&response).is_err() {
                                break;
                            }
                            let _ = stream.flush();
                        }
                        Ok(false) => break, // EOF
                        Err(_) => break,
                    }
                }
            }
        });
        (addr, conns, reqs, stop, h)
    }

    /// Fastcgi test server config (server-level pass + params; the
    /// handler claims every request — registry order: fastcgi before
    /// static). `gzip_on` enables the http-level gzip for the filter-
    /// chain scenario.
    fn fcgi_config(
        target: String,
        root: PathBuf,
        params: Vec<(String, String)>,
        gzip_on: bool,
    ) -> Arc<HttpConfig> {
        fcgi_config_inner(target, root, params, gzip_on, None, None, None)
    }

    /// `fcgi_config` with a server-level split regex (for
    /// `fastcgi_split_path_info` tests).
    fn fcgi_config_split(
        target: String,
        root: PathBuf,
        params: Vec<(String, String)>,
        split_pat: &str,
    ) -> Arc<HttpConfig> {
        let rx = crate::config::CompiledRegex::new(split_pat, false).unwrap();
        fcgi_config_inner(target, root, params, false, Some(rx), None, None)
    }

    /// `fcgi_config` with `fastcgi_keep_conn` set (for the connection
    /// reuse tests).
    fn fcgi_config_keep_conn(
        target: String,
        root: PathBuf,
        params: Vec<(String, String)>,
        keep_conn: bool,
    ) -> Arc<HttpConfig> {
        fcgi_config_inner(target, root, params, false, None, Some(keep_conn), None)
    }

    /// `fcgi_config` with an http-level `sub_filter` pair (for the
    /// replacement-vs-streaming gate tests).
    fn fcgi_config_sub(
        target: String,
        root: PathBuf,
        params: Vec<(String, String)>,
        sub: (String, String),
    ) -> Arc<HttpConfig> {
        fcgi_config_inner(
            target,
            root,
            params,
            false,
            None,
            None,
            Some(crate::config::SubFilterOverride {
                subs: Some(vec![sub]),
                ..Default::default()
            }),
        )
    }

    fn fcgi_config_inner(
        target: String,
        root: PathBuf,
        params: Vec<(String, String)>,
        gzip_on: bool,
        split: Option<crate::config::CompiledRegex>,
        keep_conn: Option<bool>,
        sub: Option<crate::config::SubFilterOverride>,
    ) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: sub.unwrap_or_default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: crate::config::FastcgiConf {
                    pass: Some(target),
                    params,
                    split,
                    index: None,
                    timeouts: crate::config::FastcgiTimeoutOverride::default(),
                    keep_conn,
                },
                server_name: vec![],
                default_server: false,
                root,
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: if gzip_on {
                crate::gzip::GzipConfig {
                    enabled: true,
                    min_length: 1,
                    types: vec!["text/html".to_string()],
                    ..Default::default()
                }
            } else {
                crate::gzip::GzipConfig::default()
            },
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        })
    }

    /// One canned HTTP response (status line + headers + blank line +
    /// body) as a single responder STDOUT record.
    fn canned(status_line: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
        let mut stream = format!("{}\r\n", status_line).into_bytes();
        for h in headers {
            stream.extend_from_slice(format!("{}\r\n", h).as_bytes());
        }
        stream.extend_from_slice(b"\r\n");
        stream.extend_from_slice(body);
        fpm_response(&[&stream])
    }

    #[test]
    fn fastcgi_get_basic_and_params() {
        let root = test_root("fcgi-basic");
        let body = b"<html>hello from php</html>";
        let resp = canned(
            "HTTP/1.1 200 OK",
            &[
                "Content-Type: text/html",
                &format!("Content-Length: {}", body.len()),
            ],
            body,
        );
        // the fake responder's address is needed in the config up front
        let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(
            faddr.to_string(),
            root.to_path_buf(),
            vec![("FFASTCGI".to_string(), "demo".to_string())],
            false,
        );
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /index.php?a=1&b=2 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, body);
        let h = |name: &str| {
            mr.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(h("content-type").as_deref(), Some("text/html"));
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        let cap = capture.lock().unwrap().clone().expect("responder 捕获");
        let p = |name: &str| {
            cap.params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(p("REQUEST_METHOD").as_deref(), Some("GET"));
        assert_eq!(p("SCRIPT_NAME").as_deref(), Some("/index.php"));
        assert_eq!(
            p("SCRIPT_FILENAME").as_deref(),
            Some(root.join("index.php").to_str().unwrap())
        );
        assert_eq!(p("DOCUMENT_ROOT").as_deref(), Some(root.to_str().unwrap()));
        assert_eq!(p("QUERY_STRING").as_deref(), Some("a=1&b=2"));
        assert_eq!(p("REQUEST_URI").as_deref(), Some("/index.php?a=1&b=2"));
        assert_eq!(p("HTTP_HOST").as_deref(), Some("t"));
        assert_eq!(p("GATEWAY_INTERFACE").as_deref(), Some("CGI/1.1"));
        assert!(p("SERVER_SOFTWARE")
            .as_deref()
            .unwrap_or("")
            .starts_with("anginx/"));
        assert_eq!(p("SERVER_PROTOCOL").as_deref(), Some("HTTP/1.1"));
        assert_eq!(p("FFASTCGI").as_deref(), Some("demo"));
        assert!(cap.body.is_empty());
    }

    #[test]
    fn fastcgi_post_body_relay() {
        let root = test_root("fcgi-post");
        let resp = canned(
            "HTTP/1.1 200 OK",
            &["Content-Type: text/plain", "Content-Length: 2"],
            b"ok",
        );
        let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"POST /index.php HTTP/1.1\r\nHost: t\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello-fcgi")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, b"ok");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        let cap = capture.lock().unwrap().clone().expect("responder 捕获");
        assert_eq!(cap.body, b"hello-fcgi");
        let p = |name: &str| {
            cap.params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(p("REQUEST_METHOD").as_deref(), Some("POST"));
        assert_eq!(p("CONTENT_LENGTH").as_deref(), Some("10"));
        assert_eq!(
            p("CONTENT_TYPE").as_deref(),
            Some("application/x-www-form-urlencoded")
        );
    }

    #[test]
    fn fastcgi_status_passthrough() {
        // a real responder response passes through as-is for any status
        // (cf. finish_proxy — no error_page intercept on real responses)
        let root = test_root("fcgi-status");
        let resp = canned(
            "HTTP/1.1 404 Not Found",
            &["Content-Type: text/plain", "Content-Length: 9"],
            b"not found",
        );
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /missing.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 404);
        assert_eq!(mr.body, b"not found");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fastcgi_premature_close_502() {
        // the responder accepts and drops without replying — cf. the
        // vendor's "upstream prematurely closed FastCGI stdout" → 502
        let root = test_root("fcgi-close");
        let (faddr, _capture, fh) = spawn_fake_fpm(Vec::new(), true);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 502);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fastcgi_large_response_multichunk() {
        // 200KB response across multiple STDOUT records — the scanner
        // accumulates across records/reads; the assembled body is exact
        let root = test_root("fcgi-big");
        let total = 200 * 1024usize;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n".to_vec();
        head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let mut first = head.clone();
        first.extend_from_slice(&body[..4096]);
        chunks.push(first);
        for c in body[4096..].chunks(40960) {
            chunks.push(c.to_vec());
        }
        let chunk_refs: Vec<&[u8]> = chunks.iter().map(|c| c.as_slice()).collect();
        let resp = fpm_response(&chunk_refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /big.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body.len(), total);
        assert_eq!(mr.body, body);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// The MSG_PEEK liveness probe behind pooled-connection reuse: an
    /// idle connection (peer open, no pending data) reads as alive; a
    /// connection whose peer closed reads as stale (EOF).
    #[test]
    fn fastcgi_conn_alive_probe() {
        let mut sv = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        let (a, b) = (sv[0], sv[1]);
        assert!(
            HttpServer::fastcgi_conn_alive(a),
            "空闲连接（对端打开、无待决数据）应判存活"
        );
        // closing the peer → the probe reads EOF → stale
        unsafe {
            libc::close(b);
        }
        assert!(
            !HttpServer::fastcgi_conn_alive(a),
            "对端关闭后应判死亡（陈旧连接）"
        );
        unsafe {
            libc::close(a);
        }
    }

    /// `fastcgi_keep_conn on` → the responder connection is pooled after
    /// a clean END_REQUEST and reused by the next request: the fake
    /// responder must see ONE connection serving TWO requests.
    #[test]
    fn fastcgi_keep_conn_reuses_connection() {
        let root = test_root("fcgi-keepalive");
        let body = b"ok";
        let resp = canned(
            "HTTP/1.1 200 OK",
            &[
                "Content-Type: text/plain",
                &format!("Content-Length: {}", body.len()),
            ],
            body,
        );
        let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
        let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], true);
        let (jh, handle, addr) = spawn_config(config);
        // request 1 on its own client connection; reading the response to
        // completion guarantees the exchange finished (and the connection
        // was pooled) before request 2 arrives — no reuse race
        {
            let mut s = connect(addr);
            s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s);
            let mr = read_message(&mut r);
            assert_eq!(mr.status, 200);
            assert_eq!(mr.body, body);
        }
        // request 2 on a fresh client connection → anginx must reuse the
        // pooled responder connection rather than open a new one
        {
            let mut s = connect(addr);
            s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s);
            let mr = read_message(&mut r);
            assert_eq!(mr.status, 200);
            assert_eq!(mr.body, body);
        }
        assert_eq!(
            conns.load(Ordering::Relaxed),
            1,
            "keep_conn 应复用同一 responder 连接"
        );
        assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
        stop.store(true, Ordering::Relaxed);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Negative control: `fastcgi_keep_conn off` → each request opens a
    /// fresh responder connection (the responder sees TWO connections).
    #[test]
    fn fastcgi_no_keep_conn_opens_fresh_connection() {
        let root = test_root("fcgi-nokeepalive");
        let body = b"ok";
        let resp = canned(
            "HTTP/1.1 200 OK",
            &[
                "Content-Type: text/plain",
                &format!("Content-Length: {}", body.len()),
            ],
            body,
        );
        let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
        let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        for _ in 0..2 {
            let mut s = connect(addr);
            s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s);
            let mr = read_message(&mut r);
            assert_eq!(mr.status, 200);
            assert_eq!(mr.body, body);
        }
        assert_eq!(
            conns.load(Ordering::Relaxed),
            2,
            "无 keep_conn → 每请求一条新连接"
        );
        assert_eq!(reqs.load(Ordering::Relaxed), 2);
        stop.store(true, Ordering::Relaxed);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fastcgi_gzip_filter_chain() {
        // the responder body rides the response-filter chain (cf.
        // finish_proxy): text/html + Accept-Encoding: gzip → compressed
        let root = test_root("fcgi-gzip");
        // a compressible body above the test config's min_length
        let body: Vec<u8> = std::iter::repeat_n(b'a', 4096).collect();
        let mut stream = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
        stream.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
        stream.extend_from_slice(&body);
        let resp = fpm_response(&[&stream]);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], true);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        let ce = mr
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
            .map(|(_, v)| v.clone());
        assert_eq!(ce.as_deref(), Some("gzip"), "gzip 过滤器应作用于响应体");
        // gzip magic bytes — the body is genuinely compressed
        assert_eq!(&mr.body[..2], &[0x1f, 0x8b]);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fastcgi_split_path_info_relay() {
        // server-level split: /index.php/about → script /index.php +
        // PATH_INFO /about (cf. ngx_http_fastcgi_split's captures[])
        let root = test_root("fcgi-split");
        let body = b"path-info ok";
        let resp = canned(
            "HTTP/1.1 200 OK",
            &[
                "Content-Type: text/html",
                &format!("Content-Length: {}", body.len()),
            ],
            body,
        );
        let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config_split(
            faddr.to_string(),
            root.to_path_buf(),
            vec![],
            "^(.+\\.php)(/.+)$",
        );
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /index.php/about?x=1 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, body);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        let cap = capture.lock().unwrap().clone().expect("responder 捕获");
        let p = |name: &str| {
            cap.params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(p("SCRIPT_NAME").as_deref(), Some("/index.php"));
        assert_eq!(
            p("SCRIPT_FILENAME").as_deref(),
            Some(root.join("index.php").to_str().unwrap())
        );
        assert_eq!(p("PATH_INFO").as_deref(), Some("/about"));
        assert_eq!(
            p("PATH_TRANSLATED").as_deref(),
            Some(root.join("about").to_str().unwrap())
        );
        // DOCUMENT_URI keeps the full normalized path (cf. $document_uri
        // = r->uri); REQUEST_URI the raw URI + query (cf. r->unparsed_uri)
        assert_eq!(p("DOCUMENT_URI").as_deref(), Some("/index.php/about"));
        assert_eq!(p("REQUEST_URI").as_deref(), Some("/index.php/about?x=1"));
        assert_eq!(p("QUERY_STRING").as_deref(), Some("x=1"));
    }

    // ---- fastcgi streaming relay tests (C1: incremental response
    // relay — the buffered path stays as the fallback) ----

    /// A single STDOUT record wrapping `payload` — no END_REQUEST
    /// (the premature-close / malformed-head scenarios: the stream
    /// ends or fails before the terminal record).
    fn fpm_stdout_record(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let pad = crate::fastcgi::padding_for(payload.len());
        crate::fastcgi::write_record_header(
            &mut out,
            crate::fastcgi::FCGI_STDOUT,
            payload.len(),
            pad,
        );
        out.extend_from_slice(payload);
        out.extend_from_slice(&vec![0u8; pad]);
        out
    }

    /// Large response without CL/TE (the typical php-fpm shape) → the
    /// streaming relay: the client framing is chunked (the buffered
    /// path would re-frame with Content-Length — the TE marker proves
    /// the relay path was taken); the body is exact across multiple
    /// reads.
    #[test]
    fn fastcgi_streamed_large_response() {
        let root = test_root("fcgi-stream-big");
        let total = 200 * 1024usize;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\r\n";
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.to_vec();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(40960) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /big.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(
            mr.header("transfer-encoding"),
            Some("chunked"),
            "流式中继应重帧为 chunked（缓冲路径会给 CL）"
        );
        assert_eq!(mr.header("content-length"), None);
        assert_eq!(mr.body.len(), total);
        assert_eq!(mr.body, body, "流式分块内容应完整有序");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// The php-fpm shape (no status line, `Status:` header) with a large
    /// body → the streaming relay: the status is inferred from the
    /// header, the header is stripped, the body rides chunked.
    #[test]
    fn fastcgi_streamed_status_header_shape() {
        let root = test_root("fcgi-stream-status");
        let total = 100 * 1024usize;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let head = b"Status: 200 OK\r\nContent-Type: text/plain\r\n\r\n";
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.to_vec();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(40960) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200, "Status: 头应推断为响应状态");
        assert_eq!(mr.header("status"), None, "Status: 头不应转发给客户端");
        assert_eq!(mr.header("transfer-encoding"), Some("chunked"));
        assert_eq!(mr.body, body);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// App-declared `TE: chunked` + a large chunk-encoded body → the
    /// relay decodes and re-encodes: the client sees one canonical
    /// `TE: chunked` + the decoded body (the app's TE header does not
    /// survive the filter — the pushed one is the single framing
    /// header).
    #[test]
    fn fastcgi_streamed_chunked_app() {
        let root = test_root("fcgi-stream-chunked-app");
        let total = 100 * 1024usize;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        // chunk-encode the body (4096-byte chunks + the terminating chunk)
        let mut encoded: Vec<u8> = Vec::new();
        for c in body.chunks(4096) {
            encoded.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
            encoded.extend_from_slice(c);
            encoded.extend_from_slice(b"\r\n");
        }
        encoded.extend_from_slice(b"0\r\n\r\n");
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        // the chunk framing spans STDOUT records (the decoder's internal
        // cache bridges the record boundaries)
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.to_vec();
        first.extend_from_slice(&encoded[..4096]);
        records.push(first);
        for c in encoded[4096..].chunks(40960) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /chunked.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.header("transfer-encoding"), Some("chunked"));
        assert_eq!(mr.body, body, "chunked 应用输出应解码后重帧转发");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// The responder sends the head + a partial body (Content-Length
    /// declared larger) and closes without END_REQUEST → the mid-stream
    /// premature close (headers already sent → the connection closes;
    /// cf. "upstream prematurely closed FastCGI stdout").
    #[test]
    fn fastcgi_streamed_premature_close() {
        let root = test_root("fcgi-stream-premature");
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100000\r\n\r\n";
        let mut payload = head.to_vec();
        payload.extend_from_slice(&[b'x'; 100]);
        // one STDOUT record, no END_REQUEST — spawn_fake_fpm writes the
        // stream then drops (EOF)
        let resp = fpm_stdout_record(&payload);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /x.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 200, "头部已发出（流式转场先于 premature close）");
        let cl: usize = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .unwrap();
        assert_eq!(cl, 100000, "CL 应透传（应用头部）");
        let mut body = vec![0u8; 100000];
        let mut filled = 0;
        let mut eof = false;
        loop {
            match r.read(&mut body[filled..]) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => filled += n,
                Err(_) => break, // timeout/reset — not a clean close
            }
        }
        assert!(eof, "premature close 应关闭连接（FIN）");
        assert_eq!(filled, 100, "只应收到关闭前已发出的 100 字节");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A malformed head (a header line without the colon separator, no
    /// END_REQUEST) → the streaming head parse rejects → 502 (equivalent
    /// to the buffered path's assemble MalformedHeader).
    #[test]
    fn fastcgi_streamed_malformed_head_502() {
        let root = test_root("fcgi-stream-badhead");
        // a malformed head inside a well-framed STDOUT record, no
        // END_REQUEST — the head parse rejects before the terminal record
        let resp = fpm_stdout_record(b"garbage-line\r\n\r\n");
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /x.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 502, "非法头部应即时 502（无需等待 END_REQUEST）");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A gzip-eligible large response (text/html + Accept-Encoding:
    /// gzip + gzip on) takes the buffered path (the relay bypasses the
    /// compression filter chain): the output is genuinely compressed
    /// and re-framed with Content-Length (no chunked TE).
    #[test]
    fn fastcgi_streamed_gzip_eligible_buffered() {
        let root = test_root("fcgi-stream-gzip");
        let total = 100 * 1024usize;
        let body: Vec<u8> = std::iter::repeat_n(b'a', total).collect();
        let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
        head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
        // the record cap is 65535 bytes — split the stream into records
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.clone();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(32768) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], true);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        let ce = mr
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
            .map(|(_, v)| v.clone());
        assert_eq!(
            ce.as_deref(),
            Some("gzip"),
            "gzip 适用响应应走缓冲路径（过滤器链压缩）"
        );
        assert_eq!(&mr.body[..2], &[0x1f, 0x8b], "响应体应真实压缩");
        assert_eq!(
            mr.header("transfer-encoding"),
            None,
            "缓冲路径不应出现 chunked TE"
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// An active sub_filter forces the buffered path on a
    /// streaming-eligible fastcgi response (the relay bypasses the
    /// response-filter chain that performs the replacement): the body
    /// arrives with the substitution applied, Content-Length derived
    /// from the final body, and no chunked re-framing.
    #[test]
    fn fastcgi_streamed_sub_filter_buffered() {
        let root = test_root("fcgi-stream-sub");
        let total = 100 * 1024usize;
        let body: Vec<u8> = std::iter::repeat_n(b'A', total).collect();
        let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
        head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
        // the record cap is 65535 bytes — split the stream into records
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.clone();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(32768) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        // sub ("AAAA" → "BB"): once → the first run shortens by 2
        let config = fcgi_config_sub(
            faddr.to_string(),
            root.to_path_buf(),
            vec![],
            ("AAAA".to_string(), "BB".to_string()),
        );
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(
            mr.header("transfer-encoding"),
            None,
            "sub_filter 激活响应应走缓冲路径（无流式 chunked 重框架）"
        );
        assert_eq!(mr.body.len(), total - 2, "替换后体长 = 原长 - 2（AAAA→BB）");
        assert_eq!(&mr.body[..2], b"BB", "替换应已应用（首处 AAAA → BB）");
        assert!(
            mr.body[2..].iter().all(|&b| b == b'A'),
            "其余字节应保持原样（once 语义）"
        );
        assert_eq!(
            mr.header("content-length")
                .and_then(|v| v.parse::<usize>().ok()),
            Some(total - 2),
            "Content-Length 应为替换后的体长（serialize 派生）"
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Content-Length consistency when the replacement changes the body
    /// length: the responder's own CL header must not survive the splice
    /// (nginx parity — ngx_http_sub_header_filter clears it; a stale CL
    /// would truncate the delivery).
    #[test]
    fn fastcgi_sub_filter_content_length() {
        let root = test_root("fcgi-sub-cl");
        // body "foo foo" (7 bytes), the responder declares Content-Length: 7
        let resp = canned(
            "HTTP/1.1 200 OK",
            &["Content-Type: text/html", "Content-Length: 7"],
            b"foo foo",
        );
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        // sub ("foo" → "foooo"): once → the body grows 7 → 9
        let config = fcgi_config_sub(
            faddr.to_string(),
            root.to_path_buf(),
            vec![],
            ("foo".to_string(), "foooo".to_string()),
        );
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(
            mr.body,
            b"foooo foo".to_vec(),
            "替换后的完整体应送达（CL 不得截断）"
        );
        assert_eq!(
            mr.header("content-length")
                .and_then(|v| v.parse::<usize>().ok()),
            Some(9),
            "Content-Length 应为替换后的体长 9（非上游陈旧的 7）"
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// `fastcgi_keep_conn` + a large streamed response: the fd is pooled
    /// at the streaming finalize (clean END_REQUEST) → the second
    /// request reuses the same responder connection.
    #[test]
    fn fastcgi_stream_keep_conn_pooling() {
        let root = test_root("fcgi-stream-keepalive");
        let total = 100 * 1024usize;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n";
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.to_vec();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(40960) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
        let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], true);
        let (jh, handle, addr) = spawn_config(config);
        // request 1: reading the response to completion guarantees the
        // exchange finished (and the fd was pooled at the finalize) before
        // request 2 arrives — the write CQE (finalize) completes before the
        // second request's CQEs (causality: the client reads the response
        // before sending the next request)
        {
            let mut s = connect(addr);
            s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .unwrap();
            s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s);
            let mr = read_message(&mut r);
            assert_eq!(mr.status, 200);
            assert_eq!(mr.body.len(), total);
            assert_eq!(mr.body, body);
        }
        // request 2 on a fresh client connection → anginx must reuse the
        // pooled responder connection
        {
            let mut s = connect(addr);
            s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .unwrap();
            s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut r = BufReader::new(s);
            let mr = read_message(&mut r);
            assert_eq!(mr.status, 200);
            assert_eq!(mr.body, body);
        }
        assert_eq!(
            conns.load(Ordering::Relaxed),
            1,
            "keep_conn 应复用同一 responder 连接（流式 finalize 回池）"
        );
        assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
        stop.store(true, Ordering::Relaxed);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Streaming-relay partial-write resubmission must keep the responder
    /// session alive (mirrors the proxy's partial-write test — dropping
    /// the session would close the responder fd mid-stream and leave the
    /// next write CQE panicking on the session expect).
    #[test]
    fn fastcgi_stream_write_partial_keeps_session() {
        let root = test_root("fcgi-stream-partial");
        let mut server = HttpServer::bind(fcgi_config(
            "127.0.0.1:1".to_string(),
            root.clone(),
            vec![],
            false,
        ))
        .unwrap();
        let mut sv = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            },
            0
        );
        let (up_fd, cl_fd) = (sv[0], sv[1]);
        let sess = Box::new(FastcgiSession {
            sockaddr: unsafe { mem::zeroed() },
            sa_len: 0,
            fd: up_fd, // a live responder fd — the partial branch must not close it
            phase: FastcgiPhase::Reading,
            read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
            req_buf: Vec::new(),
            req_off: 0,
            scanner: RecordScanner::new(),
            timeouts: ProxyTimeouts::default(),
            pool_key: None,
            head: HeadParser::new(),
            stream: Some(FastcgiStreamState {
                framing: StreamFraming::Length { total: 100 },
                sent: 0,
                finishing: false,
                end_seen: false,
                version: HttpVersion::HTTP_1_1,
                status: 200,
                headers: Vec::new(),
                keep_alive: false,
            }),
        });
        let mut conn = HttpConn::new(cl_fd, "127.0.0.1:1".parse().unwrap());
        conn.state = ConnState::FastcgiStreaming;
        conn.fastcgi = Some(sess);
        conn.write_buf = vec![0u8; 100];
        let cookie = server.slab.insert(Task::Conn(conn));
        // partial completion: 40 of 100 bytes sent → resubmit the remainder
        server.on_fastcgi_stream_write(40, cookie);
        assert!(
            unsafe { libc::fcntl(up_fd, libc::F_GETFD) } >= 0,
            "部分写重提交不得关闭 responder fd（会话丢失 → 下一次写 CQE panic）"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Incremental delivery: the responder sends the head + the first
    /// body chunk, pauses 500ms, then sends the rest — the client reads
    /// the first chunk within a 250ms window (the buffered path would
    /// hold everything until END_REQUEST → the read times out).
    #[test]
    fn fastcgi_streamed_incremental_delivery() {
        let root = test_root("fcgi-stream-incremental");
        let c1: Vec<u8> = std::iter::repeat_n(b'x', 4096).collect();
        let c2: Vec<u8> = std::iter::repeat_n(b'y', 4096).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (r1, r2) = (c1.clone(), c2.clone());
        let fh = std::thread::spawn(move || {
            let (mut stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(_) => return,
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            if !read_fastcgi_request(&mut stream).unwrap_or(false) {
                return;
            }
            // record 1: head + the first body chunk
            let mut rec = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n".to_vec();
            rec.extend_from_slice(&r1);
            let mut out: Vec<u8> = Vec::new();
            let pad = crate::fastcgi::padding_for(rec.len());
            crate::fastcgi::write_record_header(
                &mut out,
                crate::fastcgi::FCGI_STDOUT,
                rec.len(),
                pad,
            );
            out.extend_from_slice(&rec);
            out.extend_from_slice(&vec![0u8; pad]);
            if stream.write_all(&out).is_err() {
                return;
            }
            let _ = stream.flush();
            // the pause: the second write (and END_REQUEST) come later
            std::thread::sleep(std::time::Duration::from_millis(500));
            // record 2: the second chunk + END_REQUEST
            let mut out2: Vec<u8> = Vec::new();
            let pad = crate::fastcgi::padding_for(r2.len());
            crate::fastcgi::write_record_header(
                &mut out2,
                crate::fastcgi::FCGI_STDOUT,
                r2.len(),
                pad,
            );
            out2.extend_from_slice(&r2);
            out2.extend_from_slice(&vec![0u8; pad]);
            crate::fastcgi::write_record_header(&mut out2, crate::fastcgi::FCGI_END_REQUEST, 8, 0);
            out2.extend_from_slice(&0u32.to_be_bytes());
            out2.push(0);
            out2.extend_from_slice(&[0u8; 3]);
            let _ = stream.write_all(&out2);
            let _ = stream.flush();
            drop(stream);
        });
        let config = fcgi_config(addr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        // the 250ms window: the first chunk must arrive well within it
        // (the responder pauses 500ms before the second write)
        s.set_read_timeout(Some(std::time::Duration::from_millis(250)))
            .unwrap();
        s.write_all(b"GET /x.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let (status, headers) = read_head(&mut r);
        assert_eq!(status, 200);
        assert!(
            headers
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v == "chunked"),
            "无 CL/TE 应用输出应流式重帧为 chunked"
        );
        // the first chunk: readable within the window (incremental proof)
        let mut line = String::new();
        r.read_line(&mut line)
            .expect("首块应在 responder 停顿结束前送达（增量中继）");
        let size = usize::from_str_radix(line.trim(), 16).expect("chunk 尺寸行");
        let mut data = vec![0u8; size + 2];
        r.read_exact(&mut data).expect("chunk 数据");
        assert_eq!(&data[..size], &c1[..size.min(c1.len())]);
        // drain the rest (the timeout lifts — the second write comes after
        // the pause; SO_RCVTIMEO is socket-wide, the clone shares it)
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut out: Vec<u8> = Vec::new();
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let size = usize::from_str_radix(line.trim(), 16).unwrap();
            if size == 0 {
                let mut t = String::new();
                r.read_line(&mut t).unwrap();
                break;
            }
            let mut data = vec![0u8; size + 2];
            r.read_exact(&mut data).unwrap();
            out.extend_from_slice(&data[..size]);
        }
        let mut body = c1.clone();
        body.extend_from_slice(&out);
        let mut want = c1.clone();
        want.extend_from_slice(&c2);
        assert_eq!(body, want, "增量送达的完整体应精确有序");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- h2 client × FastCGI (the stream-task fastcgi backend —
    // docs/h2-fastcgi.md): the h2 wire rules + the relay parity ----

    /// h2c basic GET: 200 + exact body, the app headers forwarded, and
    /// the params carry the h2 request elements (SERVER_PROTOCOL =
    /// HTTP/2.0 — the phase engine is protocol-agnostic, cf. the
    /// design record §2.4).
    #[test]
    fn h2c_fastcgi_basic() {
        let root = test_root("h2-fcgi-basic");
        let body = b"<html>hello from php</html>";
        let resp = canned(
            "HTTP/1.1 200 OK",
            &[
                "Content-Type: text/html",
                &format!("Content-Length: {}", body.len()),
            ],
            body,
        );
        let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(
            faddr.to_string(),
            root.to_path_buf(),
            vec![("FFASTCGI".to_string(), "demo".to_string())],
            false,
        );
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php?a=1", addr);
        let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
        assert!(out.contains("HTTP/2 200"), "h2 状态异常: {:?}", out);
        assert!(
            out.to_lowercase().contains("content-type: text/html"),
            "头部转发异常: {:?}",
            out
        );
        assert!(
            out.contains(std::str::from_utf8(body).unwrap()),
            "响应体异常: {:?}",
            out
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        let cap = capture.lock().unwrap().clone().expect("responder 捕获");
        let p = |name: &str| {
            cap.params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(p("REQUEST_METHOD").as_deref(), Some("GET"));
        assert_eq!(
            p("SERVER_PROTOCOL").as_deref(),
            Some("HTTP/2.0"),
            "h2 请求应以 HTTP/2.0 协议参数下行"
        );
        assert_eq!(p("QUERY_STRING").as_deref(), Some("a=1"));
        assert_eq!(p("FFASTCGI").as_deref(), Some("demo"));
        assert!(cap.body.is_empty());
    }

    /// The php-fpm `Status:`-header shape (no status line) under h2:
    /// the deferred inference drives the HEADERS `:status`, and the
    /// `Status:` entry never rides to the client (the
    /// fastcgi_hide_headers parity).
    #[test]
    fn h2c_fastcgi_status_header_shape() {
        let root = test_root("h2-fcgi-status");
        let body = b"not found";
        // the php-fpm shape: the Status: header, no status line
        let mut stream = b"Status: 404 Not Found\r\nContent-Type: text/plain\r\n".to_vec();
        stream.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
        stream.extend_from_slice(body);
        let resp = fpm_response(&[&stream]);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
        assert!(
            out.contains("HTTP/2 404"),
            "Status: 推断应驱动 :status: {:?}",
            out
        );
        assert!(out.contains("not found"), "响应体异常: {:?}", out);
        assert!(
            !out.to_lowercase().contains("status:"),
            "Status: 头部不应透传: {:?}",
            out
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A large chunked responder response under h2: the streaming relay
    /// decodes + re-frames as window-gated DATA frames — curl receives
    /// the exact body (no chunked TE on the h2 wire; the framing is
    /// carried by END_STREAM).
    #[test]
    fn h2c_fastcgi_streamed_large() {
        let root = test_root("h2-fcgi-stream");
        let total = 100 * 1024usize;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        // chunk-encode the body (4096-byte chunks + the terminating chunk)
        let mut encoded: Vec<u8> = Vec::new();
        for c in body.chunks(4096) {
            encoded.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
            encoded.extend_from_slice(c);
            encoded.extend_from_slice(b"\r\n");
        }
        encoded.extend_from_slice(b"0\r\n\r\n");
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        // the chunk framing spans STDOUT records (the decoder's internal
        // cache bridges the record boundaries)
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.to_vec();
        first.extend_from_slice(&encoded[..4096]);
        records.push(first);
        for c in encoded[4096..].chunks(32768) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/chunked.php", addr);
        // raw bytes (the body pattern is not valid UTF-8 throughout)
        let out = std::process::Command::new("curl")
            .args(["-sS", "--max-time", "20", "--http2-prior-knowledge"])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        assert!(
            out.status.success(),
            "curl 失败: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            out.stdout, body,
            "h2 流式中继应精确送达解码体（DATA 帧重框架）"
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// An active sub_filter forces the buffered path on a
    /// streaming-eligible h2 fastcgi response (the relay bypasses the
    /// response-filter chain that performs the replacement): the DATA
    /// frames carry the replaced body (CL derived from the final
    /// length).
    #[test]
    fn h2c_fastcgi_streamed_sub_filter_buffered() {
        let root = test_root("h2-fcgi-sub");
        let total = 100 * 1024usize;
        let body: Vec<u8> = std::iter::repeat_n(b'A', total).collect();
        let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
        head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.clone();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(32768) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        // sub ("AAAA" → "BB"): once → the first run shortens by 2
        let config = fcgi_config_sub(
            faddr.to_string(),
            root.to_path_buf(),
            vec![],
            ("AAAA".to_string(), "BB".to_string()),
        );
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        let out = std::process::Command::new("curl")
            .args(["-sS", "--max-time", "20", "--http2-prior-knowledge"])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        assert!(
            out.status.success(),
            "curl 失败: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // expected body: "BB" + the remaining A's (the first AAAA run replaced)
        let mut expected = b"BB".to_vec();
        expected.extend_from_slice(&body[4..]);
        assert_eq!(
            out.stdout, expected,
            "h2 缓冲路径应送达替换后的完整体（DATA 帧重框架）"
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// h2 POST: the buffered request body feeds the STDIN stream (the
    /// event carries it — cf. the design record D6) and the params
    /// carry CONTENT_LENGTH / CONTENT_TYPE.
    #[test]
    fn h2c_fastcgi_post_body() {
        let root = test_root("h2-fcgi-post");
        let resp = canned(
            "HTTP/1.1 200 OK",
            &["Content-Type: text/plain", "Content-Length: 2"],
            b"ok",
        );
        let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        let out = std::process::Command::new("curl")
            .args([
                "-s",
                "--max-time",
                "10",
                "--http2-prior-knowledge",
                "-H",
                "Content-Type: application/x-www-form-urlencoded",
                "--data",
                "hello-fcgi",
            ])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        assert_eq!(out.stdout, b"ok");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        let cap = capture.lock().unwrap().clone().expect("responder 捕获");
        assert_eq!(cap.body, b"hello-fcgi");
        let p = |name: &str| {
            cap.params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(p("REQUEST_METHOD").as_deref(), Some("POST"));
        assert_eq!(p("CONTENT_LENGTH").as_deref(), Some("10"));
        assert_eq!(
            p("CONTENT_TYPE").as_deref(),
            Some("application/x-www-form-urlencoded")
        );
    }

    /// `fastcgi_keep_conn` under h2: two sequential requests (separate
    /// client conns) reuse one pooled responder connection (the
    /// clean-END_REQUEST pooling at the h2 completion).
    #[test]
    fn h2c_fastcgi_keep_conn_pool() {
        let root = test_root("h2-fcgi-keepalive");
        let resp = canned(
            "HTTP/1.1 200 OK",
            &["Content-Type: text/plain", "Content-Length: 2"],
            b"ok",
        );
        let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
        let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], true);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        for _ in 0..2 {
            let out = curl_h2(&["--http2-prior-knowledge"], &url);
            assert_eq!(out, "ok");
        }
        assert_eq!(
            conns.load(Ordering::Relaxed),
            1,
            "keep_conn 应在 h2 流任务间复用 responder 连接"
        );
        assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
        stop.store(true, Ordering::Relaxed);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A gzip-eligible response under h2 takes the buffered path (the
    /// relay bypasses the compression filter chain): the body is
    /// genuinely compressed (content-encoding: gzip rides; curl
    /// --compressed decompresses it back to the original).
    #[test]
    fn h2c_fastcgi_gzip_buffered() {
        let root = test_root("h2-fcgi-gzip");
        let total = 100 * 1024usize;
        let body: Vec<u8> = std::iter::repeat_n(b'a', total).collect();
        let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
        head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
        // the record cap is 65535 bytes — split the stream into records
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.clone();
        first.extend_from_slice(&body[..4096]);
        records.push(first);
        for c in body[4096..].chunks(32768) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], true);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        let out = std::process::Command::new("curl")
            .args([
                "-s",
                "--max-time",
                "20",
                "--http2-prior-knowledge",
                "--compressed",
                "-i",
            ])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let sep = text.find("\r\n\r\n").expect("头部块");
        let headers_txt = text[..sep].to_lowercase();
        let body_txt = &text[sep + 4..];
        assert!(
            headers_txt.contains("content-encoding: gzip"),
            "gzip 适用响应应走缓冲路径（过滤器链压缩）: {:?}",
            headers_txt
        );
        assert_eq!(body_txt.len(), total, "--compressed 解压后应还原原始体");
        assert!(body_txt.bytes().all(|b| b == b'a'), "解压体内容异常");
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Responder failure under h2 (accept-then-close): the buffered
    /// period hits EOF without END_REQUEST → the 502 error frames
    /// (nothing sent yet → HEADERS + DATA, cf. the special-response
    /// path).
    #[test]
    fn h2c_fastcgi_upstream_failure_502() {
        let root = test_root("h2-fcgi-fail");
        let (faddr, _capture, fh) = spawn_fake_fpm(Vec::new(), true);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
        assert!(
            out.contains("HTTP/2 502"),
            "responder 静默关闭应 502（错误帧路径）: {:?}",
            out
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// Mid-stream premature close under h2 (headers already sent):
    /// END_REQUEST never arrives → RST_STREAM (the per-stream failure
    /// analog of the HTTP/1 path's connection close — cf. h2_fail).
    #[test]
    fn h2c_fastcgi_premature_close_rst() {
        let root = test_root("h2-fcgi-premature");
        // head + a partial body (CL declared larger), no END_REQUEST —
        // spawn_fake_fpm writes the stream then drops (EOF)
        let mut payload =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100000\r\n\r\n"
                .to_vec();
        payload.extend_from_slice(&[b'x'; 100]);
        let resp = fpm_stdout_record(&payload);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        // raw h2 client: preface + SETTINGS + HEADERS(END_STREAM GET);
        // consume nothing — read the frames until the wire goes quiet
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        use crate::h2::frame::{flags, write_frame, FrameType};
        let mut req = PREFACE.to_vec();
        write_frame(FrameType::Settings, 0, 0, &[], &mut req);
        let mut block = Vec::new();
        for (n, v) in [
            (":method", &b"GET"[..]),
            (":path", &b"/x.php"[..]),
            (":scheme", &b"http"[..]),
            (":authority", &b"t"[..]),
        ] {
            block.push(0x00);
            block.push(n.len() as u8);
            block.extend_from_slice(n.as_bytes());
            block.push(v.len() as u8);
            block.extend_from_slice(v);
        }
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS | flags::END_STREAM,
            1,
            &block,
            &mut req,
        );
        s.write_all(&req).unwrap();
        let buf = drain_to(&s, Duration::from_millis(400), Duration::from_secs(5));
        // parse frames: HEADERS + DATA(100) + RST_STREAM expected
        let mut data_total = 0usize;
        let mut rst = false;
        let mut headers_count = 0;
        let mut off = 0;
        while off + 9 <= buf.len() {
            let len = ((buf[off] as usize) << 16)
                | ((buf[off + 1] as usize) << 8)
                | buf[off + 2] as usize;
            let ftype = buf[off + 3];
            if off + 9 + len > buf.len() {
                break;
            }
            match ftype {
                0x1 => headers_count += 1,
                0x0 => data_total += len,
                0x3 => rst = true,
                _ => {}
            }
            off += 9 + len;
        }
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            headers_count, 1,
            "头部应先发出（流式转场先于 premature close）"
        );
        assert_eq!(data_total, 100, "只应收到关闭前已发出的 100 字节");
        assert!(rst, "流中过早关闭应 RST_STREAM（头部已发 → 不能改写状态）");
    }

    /// h2 fastcgi relay window boundary (raw-frame client — the
    /// discriminating control, cf. the proxy's boundary test): the
    /// client advertises the default 65535 window, consumes nothing and
    /// never sends a WINDOW_UPDATE — the gated relay emits exactly the
    /// credit and then waits in silence.
    #[test]
    fn h2c_fastcgi_window_boundary_holds_at_credit() {
        let big: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let root = test_root("h2-fcgi-window");
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
            big.len()
        )
        .into_bytes();
        let mut records: Vec<Vec<u8>> = Vec::new();
        let mut first = head.clone();
        first.extend_from_slice(&big[..4096]);
        records.push(first);
        for c in big[4096..].chunks(32768) {
            records.push(c.to_vec());
        }
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let resp = fpm_response(&refs);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        // preface + SETTINGS + HEADERS(END_STREAM) — GET /x.php; no
        // WINDOW_UPDATE is ever sent (the literal new-name form keeps
        // the test independent of the encoder API)
        use crate::h2::frame::{flags, write_frame, FrameType};
        let mut req = PREFACE.to_vec();
        write_frame(FrameType::Settings, 0, 0, &[], &mut req);
        let mut block = Vec::new();
        for (n, v) in [
            (":method", &b"GET"[..]),
            (":path", &b"/x.php"[..]),
            (":scheme", &b"http"[..]),
            (":authority", &b"t"[..]),
        ] {
            block.push(0x00);
            block.push(n.len() as u8);
            block.extend_from_slice(n.as_bytes());
            block.push(v.len() as u8);
            block.extend_from_slice(v);
        }
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS | flags::END_STREAM,
            1,
            &block,
            &mut req,
        );
        s.write_all(&req).unwrap();
        let buf = drain_to(&s, Duration::from_millis(400), Duration::from_secs(5));
        // sum the DATA frame payloads
        let mut data_total = 0usize;
        let mut off = 0;
        while off + 9 <= buf.len() {
            let len = ((buf[off] as usize) << 16)
                | ((buf[off + 1] as usize) << 8)
                | buf[off + 2] as usize;
            let ftype = buf[off + 3];
            if off + 9 + len > buf.len() {
                break;
            }
            if ftype == 0x0 {
                data_total += len;
            }
            off += 9 + len;
        }
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        // credit = the default 65535 window (both levels); an ungated
        // relay would have pushed the full 200000 into the buffer
        assert_eq!(
            data_total, 65535,
            "门控中继应止于额度边界（未门控: 200000）"
        );
    }

    /// Two concurrent streams on one h2 conn (the single-active-stream
    /// queue): both fastcgi streams complete in serialization order —
    /// the queue element carries the fastcgi backend (cf. D1).
    #[test]
    fn h2c_fastcgi_queued_streams() {
        let root = test_root("h2-fcgi-queue");
        let resp = canned(
            "HTTP/1.1 200 OK",
            &["Content-Type: text/plain", "Content-Length: 2"],
            b"ok",
        );
        let (faddr, _conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        // raw h2 client: two streams in one batch (sid 1 + sid 3)
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        use crate::h2::frame::{flags, write_frame, FrameType};
        let mut req = PREFACE.to_vec();
        write_frame(FrameType::Settings, 0, 0, &[], &mut req);
        for sid in [1u32, 3] {
            let mut block = Vec::new();
            for (n, v) in [
                (":method", &b"GET"[..]),
                (":path", &b"/x.php"[..]),
                (":scheme", &b"http"[..]),
                (":authority", &b"t"[..]),
            ] {
                block.push(0x00);
                block.push(n.len() as u8);
                block.extend_from_slice(n.as_bytes());
                block.push(v.len() as u8);
                block.extend_from_slice(v);
            }
            write_frame(
                FrameType::Headers,
                flags::END_HEADERS | flags::END_STREAM,
                sid,
                &block,
                &mut req,
            );
        }
        s.write_all(&req).unwrap();
        let buf = drain_to(&s, Duration::from_millis(400), Duration::from_secs(5));
        // parse: two HEADERS + the DATA payloads (both "ok") + END_STREAM
        let mut data_total = Vec::new();
        let mut headers_count = 0;
        let mut off = 0;
        while off + 9 <= buf.len() {
            let len = ((buf[off] as usize) << 16)
                | ((buf[off + 1] as usize) << 8)
                | buf[off + 2] as usize;
            let ftype = buf[off + 3];
            if off + 9 + len > buf.len() {
                break;
            }
            match ftype {
                0x1 => headers_count += 1,
                0x0 => data_total.extend_from_slice(&buf[off + 9..off + 9 + len]),
                _ => {}
            }
            off += 9 + len;
        }
        stop.store(true, Ordering::Relaxed);
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(headers_count, 2, "两个流都应收到 HEADERS");
        assert_eq!(
            data_total,
            b"okok"[..],
            "两个流式响应体都应精确送达（队列串行化）"
        );
        assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
    }

    /// A mixed connection: a proxy stream and a fastcgi stream queue
    /// through the one H2Shared queue (the backend discriminator rides
    /// the queue element — cf. D1); both complete in arrival order.
    #[test]
    fn h2c_mixed_proxy_fastcgi_queue() {
        let root = test_root("h2-fcgi-mixed");
        let (paddr, _prx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHELLO".to_vec());
        let fresp = canned(
            "HTTP/1.1 200 OK",
            &["Content-Type: text/plain", "Content-Length: 2"],
            b"ok",
        );
        let (faddr, _fcap, fhp) = spawn_fake_fpm(fresp, false);
        // config: /p → proxy_pass; /f → fastcgi_pass (location level —
        // one content directive per location, no handler ambiguity)
        let loc = |prefix: &str,
                   pp: Option<crate::config::ProxyPassConfig>,
                   fc: crate::config::FastcgiConf|
         -> LocationConfig {
            LocationConfig {
                concat: Default::default(),
                sub_filter: Default::default(),
                kind: LocationKind::Prefix,
                fastcgi: fc,
                regex: None,
                if_modified_since: None,
                prefix: prefix.to_string(),
                root: None,
                index: None,
                etag: None,
                autoindex: None,
                error_pages: None,
                client_max_body_size: None,
                alias: None,
                try_files: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: pp,
                proxy_timeout: Default::default(),
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![
                    loc(
                        "/p",
                        Some(pp("127.0.0.1", paddr.port(), None)),
                        Default::default(),
                    ),
                    loc(
                        "/f",
                        None,
                        crate::config::FastcgiConf {
                            pass: Some(faddr.to_string()),
                            params: vec![],
                            split: None,
                            index: None,
                            timeouts: Default::default(),
                            keep_conn: None,
                        },
                    ),
                ],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);
        // raw h2 client: sid 1 → /p (proxy), sid 3 → /f (fastcgi)
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        use crate::h2::frame::{flags, write_frame, FrameType};
        let mut req = PREFACE.to_vec();
        write_frame(FrameType::Settings, 0, 0, &[], &mut req);
        for (sid, path) in [(1u32, "/p"), (3, "/f")] {
            let mut block = Vec::new();
            for (n, v) in [
                (":method", &b"GET"[..]),
                (":path", path.as_bytes()),
                (":scheme", &b"http"[..]),
                (":authority", &b"t"[..]),
            ] {
                block.push(0x00);
                block.push(n.len() as u8);
                block.extend_from_slice(n.as_bytes());
                block.push(v.len() as u8);
                block.extend_from_slice(v);
            }
            write_frame(
                FrameType::Headers,
                flags::END_HEADERS | flags::END_STREAM,
                sid,
                &block,
                &mut req,
            );
        }
        s.write_all(&req).unwrap();
        let buf = drain_to(&s, Duration::from_millis(400), Duration::from_secs(5));
        let mut data_total = Vec::new();
        let mut headers_count = 0;
        let mut off = 0;
        while off + 9 <= buf.len() {
            let len = ((buf[off] as usize) << 16)
                | ((buf[off + 1] as usize) << 8)
                | buf[off + 2] as usize;
            let ftype = buf[off + 3];
            if off + 9 + len > buf.len() {
                break;
            }
            match ftype {
                0x1 => headers_count += 1,
                0x0 => data_total.extend_from_slice(&buf[off + 9..off + 9 + len]),
                _ => {}
            }
            off += 9 + len;
        }
        handle.stop();
        jh.join().unwrap();
        fhp.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(headers_count, 2, "两个流都应收到 HEADERS");
        assert_eq!(
            data_total,
            b"HELLOok"[..],
            "代理与 fastcgi 流应经同一队列串行完成（到达序）"
        );
    }

    /// A no-body responder response (204) under h2: the buffered path
    /// (the framing is ineligible) → HEADERS(END_STREAM), no DATA.
    #[test]
    fn h2c_fastcgi_no_body_204() {
        let root = test_root("h2-fcgi-204");
        let resp = fpm_response(&[b"HTTP/1.1 204 No Content\r\n\r\n"]);
        let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
        let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("http://{}/index.php", addr);
        let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
        assert!(
            out.starts_with("HTTP/2 204"),
            "204 应经 HEADERS(END_STREAM) 送达: {:?}",
            out
        );
        let sep = out.find("\r\n\r\n").map(|i| i + 4).unwrap_or(out.len());
        assert!(
            out[sep..].trim().is_empty(),
            "204 不应携带响应体: {:?}",
            out
        );
        handle.stop();
        jh.join().unwrap();
        fh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn proxy_read_timeout_504() {
        // slow backend response (1.5s) + read timeout 200ms → 504 (cf.
        // proxy_read_timeout → NGX_HTTP_GATEWAY_TIME_OUT)
        let (backend_addr, _rx) = spawn_backend(|_| {
            std::thread::sleep(Duration::from_millis(1500));
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nL".to_vec()
        });
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: PathBuf::from("/nonexistent"),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: Some(pp("127.0.0.1", backend_addr.port(), None)),
                proxy_timeout: crate::config::ProxyTimeoutOverride {
                    read: Some(Duration::from_millis(200)),
                    ..Default::default()
                },
                ssl: false,
                reuseport: false,
                ssl_certificate: None,
                ssl_certificate_key: None,
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        s.write_all(b"GET /slow HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 504);
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_upstream_keepalive_reuse() {
        // upstream keepalive: two client requests (same connection) reuse the same upstream connection
        // (count=1 backend: without reuse the second request gets no response)
        let (backend_addr, backend_rx) =
            spawn_backend_keepalive(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
        let cfg = proxy_config_up(
            vec![crate::config::UpstreamConfig {
                name: "ka".into(),
                servers: vec![crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: backend_addr.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                }],
                keepalive: 4,
                algorithm: Default::default(),
            }],
            Some(pp("ka", 80, None)),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());

        // request 1 (new upstream connection)
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"ok");
        // request 2 (reuses the pooled upstream connection)
        s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"ok");

        // the same upstream connection receives two requests
        let m1 = String::from_utf8_lossy(&backend_rx.recv().unwrap()).into_owned();
        let m2 = String::from_utf8_lossy(&backend_rx.recv().unwrap()).into_owned();
        assert!(m1.starts_with("GET /a HTTP/1.1\r\n"), "{}", m1);
        assert!(m2.starts_with("GET /b HTTP/1.1\r\n"), "{}", m2);
        // keepalive request headers (cf. the keepalive configuration shape)
        assert!(m1.contains("Connection: keep-alive\r\n"), "{}", m1);
        assert!(m2.contains("Connection: keep-alive\r\n"), "{}", m2);
        // Host = group name
        assert!(m1.contains("Host: ka\r\n"), "{}", m1);

        handle.stop();
        jh.join().unwrap();
    }

    /// Upstream stale dead-connection retry (mirrors
    /// ngx_http_upstream_test_next line 2596 and
    /// ngx_http_upstream_next line 4413's cached → tries increment):
    /// a pooled idle connection closed by the backend fails on
    /// reuse, silently reconnecting on a fresh connection (budget =
    /// group server count + the cached increment); the client never
    /// sees a 502.
    #[test]
    fn proxy_stale_keepalive_conn_retried() {
        let (listener, _tx, _rx) = bind_backend();
        let addr = listener.local_addr().unwrap();
        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<Option<usize>>();
        std::thread::spawn(move || {
            // connection 1: answered → closed immediately (backend-side FIN — the pooled connection goes stale)
            let (mut s, _) = listener.accept().unwrap();
            let _ = read_upstream_request_opt(&mut s);
            let _ = s.write_all(&resp);
            let _ = s.flush();
            drop(s);
            let _ = closed_tx.send(None);
            // connection 2 (retry, new connection): answered normally
            let (mut s2, _) = listener.accept().unwrap();
            let m2 = read_upstream_request_opt(&mut s2);
            let _ = closed_tx.send(m2.map(|m| m.len()));
            let _ = s2.write_all(&resp);
            let _ = s2.flush();
        });
        let cfg = proxy_config_up(
            vec![crate::config::UpstreamConfig {
                name: "stale".into(),
                servers: vec![crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: addr.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                }],
                keepalive: 4,
                algorithm: Default::default(),
            }],
            Some(pp("stale", 80, None)),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());

        // request 1 (new upstream connection) → normal
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"ok");
        // wait for the backend to close connection 1 (the pooled fd becomes a stale dead connection)
        closed_rx.recv().unwrap();
        // request 2: reusing the dead connection fails → retry with a new connection (cf. the stale race)
        s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200, "死连接应静默重试而非 502");
        assert_eq!(resp2.body, b"ok");
        // the retry connection receives the replayed request
        assert!(closed_rx.recv().unwrap().unwrap() > 0);

        handle.stop();
        jh.join().unwrap();
    }

    /// In-group failed-peer switch (mirrors ngx_http_upstream_next →
    /// round_robin's next peer): the first server closes the
    /// connection before answering (EOF before headers → FT_ERROR) →
    /// round-robin switches to the second → 200.
    #[test]
    fn proxy_peer_failover_round_robin() {
        let (dead_l, _tx1, _rx1) = bind_backend();
        let dead_port = dead_l.local_addr().unwrap().port();
        let (ok_l, ok_tx, ok_rx) = bind_backend();
        let ok_port = ok_l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // first server: accepts then closes immediately (request headers never reach EOF)
            let (s, _) = dead_l.accept().unwrap();
            drop(s);
        });
        std::thread::spawn(move || {
            // second server: answers normally + signal that the request arrived
            let (mut s, _) = ok_l.accept().unwrap();
            let m = read_upstream_request_opt(&mut s);
            let _ = ok_tx.send(m.unwrap_or_default());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            let _ = s.flush();
        });
        let cfg = proxy_config_up(
            vec![crate::config::UpstreamConfig {
                name: "grp".into(),
                servers: vec![
                    crate::config::UpstreamServer {
                        host: "127.0.0.1".into(),
                        port: dead_port,
                        weight: 1,
                        max_fails: 1,
                        fail_timeout: std::time::Duration::from_secs(10),
                        down: false,
                    },
                    crate::config::UpstreamServer {
                        host: "127.0.0.1".into(),
                        port: ok_port,
                        weight: 1,
                        max_fails: 1,
                        fail_timeout: std::time::Duration::from_secs(10),
                        down: false,
                    },
                ],
                keepalive: 0,
                algorithm: Default::default(),
            }],
            Some(pp("grp", 80, None)),
            vec![],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = connect(addr);
        let mut r = BufReader::new(s.try_clone().unwrap());
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200, "失败对等应切换到下一台");
        assert_eq!(resp.body, b"ok");
        // The second server received the replayed request
        assert!(!ok_rx.recv().unwrap().is_empty());
        handle.stop();
        jh.join().unwrap();
    }

    // ---- TLS e2e ----

    /// Test certificate verifier: accepts any certificate (for
    /// self-signed e2e — the client-side mirror of nginx's
    /// ssl_verify_client off semantics).
    #[derive(Debug)]
    struct AcceptAnyVerifier;

    impl rustls::client::danger::ServerCertVerifier for AcceptAnyVerifier {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            vec![
                rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
                rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
                rustls::SignatureScheme::ED25519,
                rustls::SignatureScheme::RSA_PSS_SHA256,
                rustls::SignatureScheme::RSA_PKCS1_SHA256,
            ]
        }
    }

    /// TLS test environment: self-signed certificate (rcgen) +
    /// listen ssl server.
    fn tls_test_server(name: &str) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let root = test_root(name);
        let cert_path = root.join("server.pem");
        let key_path = root.join("server.key");
        fs::write(&cert_path, cert.cert.pem()).unwrap();
        fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.clone(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: true,
                reuseport: false,
                ssl_certificate: Some(cert_path),
                ssl_certificate_key: Some(key_path),
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        spawn_config(config)
    }

    fn tls_client(addr: SocketAddr) -> (std::net::TcpStream, rustls::ClientConnection) {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
            .with_no_client_auth();
        let client = rustls::ClientConnection::new(
            Arc::new(cfg),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        (stream, client)
    }

    /// Full TLS client exchange: drive the handshake → send the
    /// request once completed → read the response (status line +
    /// headers + CL body; EOF finalize). Per the client-manual
    /// pattern: process output must be written back via write_tls
    /// (otherwise Finished stalls).
    fn tls_exchange(
        stream: &mut TcpStream,
        client: &mut rustls::ClientConnection,
        request: &[u8],
    ) -> (u16, Vec<u8>) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut sent_request = false;
        // ClientHello flush (already queued after new — without flushing, a two-way deadlock)
        client.write_tls(&mut *stream).unwrap();
        loop {
            // extract the decrypted plaintext (rustls Reader non-blocking — WouldBlock = none yet)
            let mut r = client.reader();
            match std::io::Read::read_to_end(&mut r, &mut buf) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("tls plaintext: {}", e),
            }
            if !sent_request && !client.is_handshaking() {
                // handshake complete → send the request (before the blocking read — in the
                // second-request scenario, reading first would deadlock both ways)
                let mut w = client.writer();
                std::io::Write::write_all(&mut w, request).unwrap();
                sent_request = true;
                client.write_tls(&mut *stream).unwrap();
                continue;
            }
            if sent_request {
                // integrity decision: header block + CL body
                let complete = buf
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|hs| {
                        let head = String::from_utf8_lossy(&buf[..hs]).into_owned();
                        let cl: usize = head
                            .lines()
                            .skip(1)
                            .filter_map(|l| l.split_once(':'))
                            .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                            .map(|(_, v)| v.trim().parse().unwrap_or(0))
                            .next()
                            .unwrap_or(0);
                        buf.len() >= hs + 4 + cl
                    })
                    .unwrap_or(false);
                if complete {
                    break;
                }
            }
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                // EOF: wrap-up handling (no close_notify scenario)
                let _ = client.process_new_packets();
                let mut r = client.reader();
                let _ = std::io::Read::read_to_end(&mut r, &mut buf);
                break;
            }
            // feed + process interleaved (the rustls backpressure protocol):
            // read_tls consumes at most the deframer's spare capacity per call
            // (the slice reader auto-advances), and process_new_packets pops
            // complete records to free that capacity — feeding a whole chunk
            // without processing hits the deframer limit ("message buffer
            // full"), and ignoring the consumed count silently drops tail
            // bytes and desynchronizes the record stream
            let mut rest: &[u8] = &tmp[..n];
            while !rest.is_empty() {
                if client.read_tls(&mut rest).unwrap() == 0 {
                    break;
                }
                client.process_new_packets().unwrap();
                let mut r = client.reader();
                match std::io::Read::read_to_end(&mut r, &mut buf) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("tls plaintext: {}", e),
                }
            }
            // write back the handshake messages produced by process (cf. the wants_write semantics)
            client.write_tls(&mut *stream).unwrap();
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut lines = text.split("\r\n");
        let status_line = lines.next().unwrap().to_string();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let hs = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .unwrap();
        (status, buf[hs..].to_vec())
    }

    #[test]
    fn tls_get_200() {
        let (jh, handle, addr) = tls_test_server("tls200");
        let (mut stream, mut client) = tls_client(addr);
        let (status, body) = tls_exchange(
            &mut stream,
            &mut client,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tls200"));
    }

    #[test]
    fn tls_keepalive_two_requests() {
        // two requests on one TLS connection (keep-alive: plaintext pipeline reused after the handshake)
        let (jh, handle, addr) = tls_test_server("tlska");
        let (mut stream, mut client) = tls_client(addr);
        let (status1, body1) = tls_exchange(
            &mut stream,
            &mut client,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(status1, 200);
        assert_eq!(body1, b"hello world");
        // second request: reuses the same TLS connection (tls_exchange idempotent — when the
        // handshake is complete, the first loop iteration sends the request)
        let (status2, body2) = tls_exchange(
            &mut stream,
            &mut client,
            b"GET /index.html HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status2, 200);
        assert_eq!(body2, b"<h1>index</h1>");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlska"));
    }

    /// TLS graceful close: close_notify sent before connection
    /// destruction (mirrors ngx_ssl_shutdown). rustls-side
    /// observation: `IoState::peer_has_closed` (the
    /// has_received_close_notify sticky flag — the alert may already
    /// have been consumed during the exchange, still reachable).
    #[test]
    fn tls_close_notify() {
        let (jh, handle, addr) = tls_test_server("tlscn");
        let (mut stream, mut client) = tls_client(addr);
        let (status, body) = tls_exchange(
            &mut stream,
            &mut client,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");

        // server closes the connection: the close_notify record should arrive before FIN
        let mut tmp = [0u8; 4096];
        let mut closed = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !closed && std::time::Instant::now() < deadline {
            // sticky-state pre-check (an alert may already have been processed during exchange)
            closed = client.process_new_packets().unwrap().peer_has_closed();
            if closed {
                break;
            }
            match stream.read(&mut tmp) {
                Ok(0) => break, // EOF without close_notify
                Ok(n) => {
                    client.read_tls(&mut &tmp[..n]).unwrap();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break, // read timeout
                Err(e) => panic!("tls read: {}", e),
            }
        }
        assert!(closed, "未收到 close_notify");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlscn"));
    }

    // ---- HTTP/2 e2e (driven by curl --http2; Linux curl + nghttp2) ----

    fn curl_h2(args: &[&str], url: &str) -> String {
        let out = std::process::Command::new("curl")
            .arg("-s")
            .args(["--max-time", "10"])
            .args(args)
            .arg(url)
            .output()
            .expect("curl 不可用（Linux 环境）");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn h2c_prior_knowledge_get() {
        let root = test_root("h2c");
        let (jh, handle, addr) = spawn(&root);
        let url = format!("http://{}/hello.txt", addr);
        let body = curl_h2(&["--http2-prior-knowledge"], &url);
        assert!(body.contains("hello world"), "h2c 响应异常: {:?}", body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// h2 proxy_pass: h2c requests are relayed upstream by stream
    /// tasks; HEADERS/DATA frames are sent back.
    #[test]
    fn h2c_proxy_pass() {
        let (backend_addr, _rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHELLO".to_vec());
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let url = format!("http://{}/x", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2-prior-knowledge", "-i"])
            .arg(&url)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("HTTP/2 200"), "h2 状态头异常: {:?}", text);
        assert!(text.contains("HELLO"), "h2 proxy 响应异常: {:?}", text);
        handle.stop();
        jh.join().unwrap();
    }

    /// h2c on a shared listener: :authority (Host) routes within the
    /// listener group (cf. ngx_http_v2 → ngx_http_find_virtual_server).
    #[test]
    fn h2c_shared_listener_host_routing() {
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.addr;
        let root_p = test_root("h2host_p");
        let root_q = test_root("h2host_q");
        fs::write(root_p.join("who.txt"), b"P-body").unwrap();
        fs::write(root_q.join("who.txt"), b"Q-body").unwrap();
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: addr,
            fastcgi: Default::default(),
            server_name: names.iter().map(|s| s.to_string()).collect(),
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![srv(&[], &root_q), srv(&["p.host"], &root_p)],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_with_listener(config, listener);
        let resolve = format!("p.host:{}:127.0.0.1", addr.port());
        let url = format!("http://p.host:{}/who.txt", addr.port());
        let body = curl_h2(
            &["--http2-prior-knowledge", "--resolve", resolve.as_str()],
            &url,
        );
        assert!(
            body.contains("P-body"),
            "h2 同监听器 Host 路由异常: {:?}",
            body
        );
        let resolve_q = format!("q.host:{}:127.0.0.1", addr.port());
        let url_q = format!("http://q.host:{}/who.txt", addr.port());
        let body_q = curl_h2(
            &["--http2-prior-knowledge", "--resolve", resolve_q.as_str()],
            &url_q,
        );
        assert!(body_q.contains("Q-body"), "h2 默认路由异常: {:?}", body_q);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_p);
        let _ = fs::remove_dir_all(&root_q);
    }

    /// h2c cross-listener: :authority naming another listener's server must
    /// not hijack (the h2 request path resolves the virtual server within
    /// the connection's listener group).
    #[test]
    fn h2c_cross_listener_host_scoped() {
        let root_p = test_root("h2x_p");
        let root_q = test_root("h2x_q");
        fs::write(root_p.join("who.txt"), b"P-body").unwrap();
        fs::write(root_q.join("who.txt"), b"Q-body").unwrap();
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
            fastcgi: Default::default(),
            server_name: names.iter().map(|s| s.to_string()).collect(),
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![srv(&["p.host"], &root_p), srv(&[], &root_q)],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let mut server = HttpServer::bind(config).unwrap();
        let addrs = server.local_addrs();
        assert_eq!(addrs.len(), 2, "两个独立 :0 监听器");
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });
        let resolve = format!("p.host:{}:127.0.0.1", addrs[1].port());
        let url = format!("http://p.host:{}/who.txt", addrs[1].port());
        let body = curl_h2(
            &["--http2-prior-knowledge", "--resolve", resolve.as_str()],
            &url,
        );
        assert!(
            body.contains("Q-body"),
            "h2 跨监听器 Host 不应劫持: {:?}",
            body
        );
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_p);
        let _ = fs::remove_dir_all(&root_q);
    }

    /// h2 synthesized upstream failure: the error_page lookup resolves the
    /// virtual server scoped to the connection's listener (H2Shared carries
    /// the listener index — the stream tasks have no conn access).
    #[test]
    fn h2c_upstream_failure_error_page_scoped() {
        // dead port: bind then drop → connect refused
        let dead_port = {
            let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            l.addr.port()
        };
        let root_p = test_root("h2err_p");
        let root_q = test_root("h2err_q");
        fs::write(root_p.join("err502.html"), b"P-ERR").unwrap();
        fs::write(root_q.join("err502.html"), b"Q-ERR").unwrap();
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
            fastcgi: Default::default(),
            server_name: names.iter().map(|s| s.to_string()).collect(),
            default_server: false,
            root: root.to_path_buf(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: Some(vec![ErrorPageConfig {
                codes: vec![502],
                overwrite: None,
                target: "/err502.html".into(),
            }]),
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: Some(pp("127.0.0.1", dead_port, None)),
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![srv(&["p.host"], &root_p), srv(&[], &root_q)],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let mut server = HttpServer::bind(config).unwrap();
        let addrs = server.local_addrs();
        assert_eq!(addrs.len(), 2, "两个独立 :0 监听器");
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            server.run().expect("server run failed");
        });
        // h2c to listener 1 with :authority naming listener 0's server →
        // the synthesized 502 must resolve listener 1's default server
        let resolve = format!("p.host:{}:127.0.0.1", addrs[1].port());
        let url = format!("http://p.host:{}/x", addrs[1].port());
        let body = curl_h2(
            &["--http2-prior-knowledge", "--resolve", resolve.as_str()],
            &url,
        );
        assert!(
            body.contains("Q-ERR"),
            "h2 合成错误的 error_page 应按监听器解析: {:?}",
            body
        );
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_p);
        let _ = fs::remove_dir_all(&root_q);
    }

    /// TLS-h2 proxy (mirrors the ALPN-h2 ssl proxy path): stream
    /// tasks write encrypted response frames via the shared rustls
    /// session (H2Shared.tls).
    #[test]
    fn h2_tls_proxy_pass() {
        let (backend_addr, _rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHELLO".to_vec());
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let root = test_root("h2-tls-proxy");
        let cert_path = root.join("server.pem");
        let key_path = root.join("server.key");
        fs::write(&cert_path, cert.cert.pem()).unwrap();
        fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                fastcgi: Default::default(),
                server_name: vec![],
                default_server: false,
                root: root.clone(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::Prefix,
                    fastcgi: Default::default(),
                    regex: None,
                    if_modified_since: None,
                    prefix: "/".into(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    alias: None,
                    try_files: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: Some(pp("127.0.0.1", backend_addr.port(), None)),
                    proxy_timeout: Default::default(),
                    keepalive_timeout: None,
                    client_header_timeout: None,
                    sendfile: None,
                    proxy_intercept_errors: None,
                    resolver: None,
                    resolver_timeout: None,
                    max_ranges: None,
                    next_upstream: None,
                    next_upstream_tries: None,
                    next_upstream_timeout: None,
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
                proxy_pass: None,
                proxy_timeout: Default::default(),
                ssl: true,
                reuseport: false,
                ssl_certificate: Some(cert_path),
                ssl_certificate_key: Some(key_path),
                keepalive_timeout: None,
                client_header_timeout: None,
                sendfile: None,
                proxy_intercept_errors: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);
        let url = format!("https://{}/x", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2", "-k", "-i"])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("HTTP/2 200"), "TLS-h2 状态头异常: {:?}", text);
        assert!(text.contains("HELLO"), "TLS-h2 proxy 响应异常: {:?}", text);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// h2 proxy async DNS (mirrors ngx_resolver — with no resolver
    /// configured the DNS thread falls back to the system
    /// resolver): a localhost name is delivered after DnsJob
    /// suspension + heartbeat continuation.
    #[test]
    fn h2_proxy_async_dns() {
        let (backend_addr, _rx) =
            spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHELLO".to_vec());
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("localhost", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let url = format!("http://{}/x", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2-prior-knowledge", "-i"])
            .arg(&url)
            .output()
            .expect("curl 不可用");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            text.contains("HTTP/2 200"),
            "异步 DNS h2 proxy 异常: {:?}",
            text
        );
        assert!(
            text.contains("HELLO"),
            "异步 DNS h2 proxy 响应异常: {:?}",
            text
        );
        handle.stop();
        jh.join().unwrap();
    }

    /// h2 upstream pool reuse (mirrors
    /// ngx_http_upstream_keepalive_module — only groups configured
    /// with keepalive enter the pool): after the first stream
    /// completes its upstream fd enters the pool; the second stream
    /// (from a new client connection) reuses the same upstream
    /// connection — proven by the keepalive backend receiving both
    /// requests on a single connection.
    #[test]
    fn h2_upstream_pool_reuse() {
        let (backend_addr, backend_rx) =
            spawn_backend_keepalive(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHELLO".to_vec());
        let cfg = proxy_config_up(
            vec![crate::config::UpstreamConfig {
                name: "g".into(),
                servers: vec![crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: backend_addr.port(),
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: false,
                }],
                keepalive: 4,
                algorithm: Default::default(),
            }],
            None,
            vec![("/".to_string(), Some(pp("g", 80, None)))],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let url = format!("http://{}/x", addr);
        for _ in 0..2 {
            let out = std::process::Command::new("curl")
                .args(["-s", "--max-time", "10", "--http2-prior-knowledge"])
                .arg(&url)
                .output()
                .expect("curl 不可用");
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(text, "HELLO", "h2 池复用响应异常: {:?}", text);
            // first-stream wrap-up (fd into the pool) precedes the second stream's pool fetch
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        // both requests go through the **same** upstream connection (the backend accepts only once;
        // a second-stream new connection would not receive the second request)
        backend_rx.recv().unwrap();
        backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    /// h2 proxy single-active-stream constraint (deviation note):
    /// two proxy requests on one connection are queued and
    /// serialized; both are delivered normally.
    #[test]
    fn h2c_proxy_queued_streams() {
        // per-stream independent upstream connections (deviation: no pool reuse) → two-connection backend
        let backend_addr = spawn_backend_n(
            |_| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHELLO".to_vec(),
            2,
        );
        let cfg = proxy_config(
            None,
            vec![(
                "/".to_string(),
                Some(pp("127.0.0.1", backend_addr.port(), None)),
            )],
        );
        let (jh, handle, addr) = spawn_config(cfg);
        let url1 = format!("http://{}/a", addr);
        let url2 = format!("http://{}/b", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2-prior-knowledge"])
            .arg(&url1)
            .arg(&url2)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(text.matches("HELLO").count(), 2, "双流响应异常: {:?}", text);
        handle.stop();
        jh.join().unwrap();
    }

    /// Priority queue selection (mirrors ngx_http_v2's
    /// rank/rel_weight ordering): unsatisfied dependencies are
    /// skipped, shallower rank first, within the same rank larger
    /// rel_weight first, all-equal falls back to arrival order,
    /// cyclic dependencies fall back to FIFO.
    #[test]
    fn h2_queue_priority_ordering() {
        fn queued(id: u32, dep: u32, weight: u32) -> H2Queued {
            H2Queued {
                stream_id: id,
                req: ParsedRequest {
                    line: RequestLine {
                        method: Method::Get,
                        uri: b"/x".to_vec(),
                        args: None,
                        version: HttpVersion { major: 2, minor: 0 },
                        uri_flags: UriFlags::default(),
                    },
                    headers: vec![],
                },
                backend: H2Backend::Proxy {
                    pass: ProxyPassConfig {
                        host: "127.0.0.1".into(),
                        port: 80,
                        uri: None,
                    },
                    upstream_uri: Vec::new(),
                    timeouts: Default::default(),
                    retry: Default::default(),
                },
                body: Vec::new(),
                priority: StreamPriority {
                    dependency: dep,
                    weight,
                    exclusive: false,
                    // test context: uniform rank 1 (rel = weight/256 simulates the
                    // root-child formula); rank ordering verified separately
                    rank: 1,
                    rel_weight: weight as f64 / 256.0,
                },
            }
        }
        fn queued_rank(id: u32, dep: u32, rank: u32, rel: f64) -> H2Queued {
            let mut q = queued(id, dep, 1);
            q.priority.rank = rank;
            q.priority.rel_weight = rel;
            q
        }
        let mut sh = H2Shared::new();
        // A(3, no dependency, w1), B(5, depends on 3, w1), C(7, no dependency, w16)
        sh.queue.push_back(queued(3, 0, 1));
        sh.queue.push_back(queued(5, 3, 1));
        sh.queue.push_back(queued(7, 0, 16));
        // C has the highest weight and no dependency
        assert_eq!(sh.take_next_queued().unwrap().stream_id, 7);
        // B depends on 3 still in the queue → blocked; A can run
        assert_eq!(sh.take_next_queued().unwrap().stream_id, 3);
        // after A is taken, B's dependency is satisfied
        assert_eq!(sh.take_next_queued().unwrap().stream_id, 5);
        assert!(sh.take_next_queued().is_none());

        // cyclic dependency (1↔2) → FIFO queue-head fallback (deadlock prevention)
        let mut sh2 = H2Shared::new();
        sh2.queue.push_back(queued(1, 2, 1));
        sh2.queue.push_back(queued(2, 1, 1));
        assert_eq!(sh2.take_next_queued().unwrap().stream_id, 1);
        assert_eq!(sh2.take_next_queued().unwrap().stream_id, 2);

        // rank order: shallower wins (cf. rank ascending — a deep node with high rel does not yield)
        let mut sh3 = H2Shared::new();
        sh3.queue.push_back(queued_rank(11, 0, 2, 1.0)); // deep, high rel
        sh3.queue.push_back(queued_rank(13, 0, 1, 1.0 / 256.0)); // shallow
        assert_eq!(sh3.take_next_queued().unwrap().stream_id, 13);
        assert_eq!(sh3.take_next_queued().unwrap().stream_id, 11);

        // same rank: larger rel_weight first (cf. rel_weight descending)
        let mut sh4 = H2Shared::new();
        sh4.queue.push_back(queued_rank(21, 0, 1, 0.5));
        sh4.queue.push_back(queued_rank(23, 0, 1, 2.0));
        assert_eq!(sh4.take_next_queued().unwrap().stream_id, 23);
        assert_eq!(sh4.take_next_queued().unwrap().stream_id, 21);
    }

    #[test]
    fn h2c_multiplexed_requests() {
        // two requests on one connection (multiplexing)
        let root = test_root("h2mux");
        let (jh, handle, addr) = spawn(&root);
        let url1 = format!("http://{}/hello.txt", addr);
        let url2 = format!("http://{}/index.html", addr);
        let out = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", "--http2-prior-knowledge"])
            .arg(&url1)
            .arg(&url2)
            .output()
            .unwrap();
        let body = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(body.contains("hello world"), "{:?}", body);
        assert!(body.contains("<h1>index</h1>"), "{:?}", body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn h2c_post_body() {
        // POST + body (static 405 with proxy absent — verifying the request arrives intact and
        // the body does not break the stream)
        let root = test_root("h2post");
        let (jh, handle, addr) = spawn(&root);
        let url = format!("http://{}/hello.txt", addr);
        let out = std::process::Command::new("curl")
            .args([
                "-s",
                "--max-time",
                "10",
                "--http2-prior-knowledge",
                "-X",
                "POST",
                "-d",
                "payload",
            ])
            .arg(&url)
            .output()
            .unwrap();
        let body = String::from_utf8_lossy(&out.stdout).into_owned();
        // static + POST → 405 built-in page
        assert!(body.contains("405"), "{:?}", body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tls_alpn_h2_get() {
        // TLS ALPN negotiates h2
        let (jh, handle, addr) = tls_test_server("tlsalpn");
        let url = format!("https://{}/hello.txt", addr);
        let body = curl_h2(&["--insecure", "--http2"], &url);
        assert!(body.contains("hello world"), "TLS h2 响应异常: {:?}", body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlsalpn"));
    }

    /// An http/1.1-only ALPN offer is served over HTTP/1.1 (cf. the
    /// nginx ALPN list h2 + http/1.1 — an h2-only list rejected such
    /// clients at the handshake).
    #[test]
    fn tls_alpn_http11_only_get() {
        let (jh, handle, addr) = tls_test_server("tlsalpn11");
        let url = format!("https://{}/hello.txt", addr);
        let body = curl_h2(&["--insecure", "--http1.1"], &url);
        assert!(
            body.contains("hello world"),
            "TLS http/1.1 响应异常: {:?}",
            body
        );
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlsalpn11"));
    }

    /// TLS large-response streaming regression: a multi-chunk file
    /// body over TLS (h1 chunk loop and h2 frame-batch path) must
    /// arrive complete — previously the transfer stalled after the
    /// first write cycle, truncating every TLS response larger than
    /// a single record batch.
    #[test]
    fn tls_large_body_h1() {
        let (jh, handle, addr) = tls_test_server("tlsbig1");
        let root = std::env::temp_dir().join("ioring-http-test-tlsbig1");
        let unit = b"anginx-tls-large-body-regression-0123456789";
        let mut body: Vec<u8> = Vec::with_capacity(307200);
        while body.len() < 307200 {
            body.extend_from_slice(unit);
        }
        body.truncate(307200);
        fs::write(root.join("big.bin"), &body).unwrap();
        let (mut stream, mut client) = tls_client(addr);
        let (status, got) = tls_exchange(
            &mut stream,
            &mut client,
            b"GET /big.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        assert_eq!(
            got.len(),
            body.len(),
            "TLS h1 大响应被截断: 收到 {} 字节, 期望 {}",
            got.len(),
            body.len()
        );
        assert_eq!(got, body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Same large-body regression over TLS + ALPN h2 (the frame-batch
    /// write path encrypts the whole frame set in one pass).
    #[test]
    fn tls_large_body_h2() {
        let (jh, handle, addr) = tls_test_server("tlsbig2");
        let root = std::env::temp_dir().join("ioring-http-test-tlsbig2");
        let unit = b"anginx-tls-large-body-regression-0123456789";
        let mut body: Vec<u8> = Vec::with_capacity(307200);
        while body.len() < 307200 {
            body.extend_from_slice(unit);
        }
        body.truncate(307200);
        fs::write(root.join("big.bin"), &body).unwrap();
        let url = format!("https://{}/big.bin", addr);
        let out = curl_h2(&["--insecure", "--http2"], &url);
        assert_eq!(
            out.len(),
            body.len(),
            "TLS h2 大响应被截断: 收到 {} 字节, 期望 {}",
            out.len(),
            body.len()
        );
        assert_eq!(out.as_bytes(), &body[..]);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// SNI multi-certificate selection (mirrors ngx_http_ssl_module's
    /// server_name → certificate): exact / leading wildcard /
    /// miss-fallback (default_server semantics) — three paths,
    /// asserting the peer certificate matches the expected DER.
    /// parse_client_hello_sni (minimal ClientHello construction —
    /// record + handshake header + fixed-length fields + SNI
    /// extension; truncated/non-handshake → None).
    #[test]
    fn parse_client_hello_sni_unit() {
        // server_name extension data: list(len2 + entry(type1 + len2 + name))
        let mut ext_data = Vec::new();
        let entry: Vec<u8> = {
            let mut e = Vec::new();
            e.push(0u8); // host_name
            e.extend_from_slice(&9u16.to_be_bytes());
            e.extend_from_slice(b"test.host");
            e
        };
        ext_data.extend_from_slice(&(entry.len() as u16).to_be_bytes());
        ext_data.extend_from_slice(&entry);

        let mut ch = Vec::new();
        ch.extend_from_slice(&[3, 3]); // client_version(2) (uint16)
        ch.extend_from_slice(&[0u8; 32]); // random
        ch.push(0); // session_id len
        ch.extend_from_slice(&[0, 2, 0x00, 0x2f]); // cipher_suites(2)
        ch.extend_from_slice(&[1, 0]); // compression
        ch.extend_from_slice(&((ext_data.len() + 4) as u16).to_be_bytes()); // extensions len (incl. type/len headers)
        ch.extend_from_slice(&0u16.to_be_bytes()); // ext type: server_name
        ch.extend_from_slice(&(ext_data.len() as u16).to_be_bytes()); // ext len
        ch.extend_from_slice(&ext_data);

        let hs_len = ch.len();
        let mut buf = Vec::new();
        buf.push(0x16); // TLS record: handshake
        buf.extend_from_slice(&[3, 3]);
        buf.extend_from_slice(&((4 + hs_len) as u16).to_be_bytes()); // record len
        buf.push(1); // handshake type: ClientHello
        buf.extend_from_slice(&[(hs_len >> 16) as u8, (hs_len >> 8) as u8, hs_len as u8]);
        buf.extend_from_slice(&ch);

        assert_eq!(parse_client_hello_sni(&buf).as_deref(), Some("test.host"));
        // truncated (record declared length beyond actual receipt) → None (fragmented ClientHello retry)
        assert_eq!(parse_client_hello_sni(&buf[..buf.len() - 5]), None);
        // non-handshake record → None
        assert_eq!(
            parse_client_hello_sni(&[0x17, 3, 3, 0, 5, 0, 0, 0, 0, 0]),
            None
        );
        // empty buffer → None
        assert_eq!(parse_client_hello_sni(&[]), None);
    }

    #[test]
    fn tls_sni_multi_cert_selection() {
        let cert_a = rcgen::generate_simple_self_signed(vec!["alpha.local".to_string()]).unwrap();
        let cert_w = rcgen::generate_simple_self_signed(vec!["wild.local".to_string()]).unwrap();
        let cert_f =
            rcgen::generate_simple_self_signed(vec!["fallback.local".to_string()]).unwrap();
        // longest-suffix / trailing-wildcard / regex case certificates (cf. the wc_head/wc_tail chain +
        // regex server_name)
        let cert_ds =
            rcgen::generate_simple_self_signed(vec!["sub.deep.local".to_string()]).unwrap();
        let cert_d = rcgen::generate_simple_self_signed(vec!["deep.local".to_string()]).unwrap();
        let cert_t =
            rcgen::generate_simple_self_signed(vec!["tailwild.example".to_string()]).unwrap();
        let cert_r = rcgen::generate_simple_self_signed(vec!["regex.sni".to_string()]).unwrap();
        let root = test_root("sni");
        let write_cert = |name: &str, c: &rcgen::Certificate, kp: &rcgen::KeyPair| {
            let cp = root.join(format!("{}.pem", name));
            let kpath = root.join(format!("{}.key", name));
            fs::write(&cp, c.pem()).unwrap();
            fs::write(&kpath, kp.serialize_pem()).unwrap();
            (cp, kpath)
        };
        let (ca, ka) = write_cert("a", &cert_a.cert, &cert_a.key_pair);
        let (cw, kw) = write_cert("w", &cert_w.cert, &cert_w.key_pair);
        let (cf, kf) = write_cert("f", &cert_f.cert, &cert_f.key_pair);
        let (cds, kds) = write_cert("ds", &cert_ds.cert, &cert_ds.key_pair);
        let (cd, kd) = write_cert("d", &cert_d.cert, &cert_d.key_pair);
        let (ct, kt) = write_cert("t", &cert_t.cert, &cert_t.key_pair);
        let (cr, kr) = write_cert("r", &cert_r.cert, &cert_r.key_pair);
        // shared listener: all vhosts declare the pre-bound address — one
        // listener group (a `:0` declaration per server would split them
        // onto independent listeners)
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.addr;
        let server = |names: Vec<&str>, cert: PathBuf, key: PathBuf| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: addr,
            fastcgi: Default::default(),
            server_name: names.into_iter().map(String::from).collect(),
            default_server: false,
            root: root.clone(),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: true,
            reuseport: false,
            ssl_certificate: Some(cert),
            ssl_certificate_key: Some(key),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![
                server(vec!["alpha.local"], ca, ka),
                server(vec!["*.wild.local"], cw, kw),
                server(vec![], cf, kf), // fallback (default_server semantics)
                server(vec!["*.sub.deep.local"], cds, kds), // longest-suffix winner
                server(vec!["*.deep.local"], cd, kd), // short suffix
                server(vec!["tailwild.*"], ct, kt), // trailing wildcard
                server(vec!["~^regex\\.sni$"], cr, kr), // regex
            ],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_with_listener(config, listener);

        let check_cert = |sni: &str, expect: &rcgen::Certificate| {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
                .with_no_client_auth();
            let mut client = rustls::ClientConnection::new(
                Arc::new(cfg),
                rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap(),
            )
            .unwrap();
            client.write_tls(&mut stream).unwrap();
            let mut tmp = [0u8; 4096];
            while client.is_handshaking() {
                let n = stream.read(&mut tmp).unwrap();
                assert!(n > 0, "SNI {} 握手中断", sni);
                client.read_tls(&mut &tmp[..n]).unwrap();
                client.process_new_packets().unwrap();
                client.write_tls(&mut stream).unwrap();
            }
            let peer = client.peer_certificates();
            assert_eq!(
                peer.and_then(|p| p.first()).map(|c| c.as_ref()),
                Some(expect.der().as_ref()),
                "SNI {} 证书不符期望",
                sni
            );
        };

        check_cert("alpha.local", &cert_a.cert); // exact match
        check_cert("x.wild.local", &cert_w.cert); // first-label wildcard
        check_cert("no.match.local", &cert_f.cert); // miss → fallback
        check_cert("localhost", &cert_f.cert); // unregistered name → fallback
                                               // longest suffix wins (cf. the wc_head chain): *.sub.deep.local beats
                                               // *.deep.local
        check_cert("x.sub.deep.local", &cert_ds.cert);
        check_cert("y.deep.local", &cert_d.cert);
        // trailing wildcard prefix.* (cf. wc_tail)
        check_cert("tailwild.example", &cert_t.cert);
        // regex server_name (cf. the ngx_http_core_server_name regex)
        check_cert("regex.sni", &cert_r.cert);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// SNI server preference (mirrors ngx_http_ssl_servername — the
    /// SNI-matched server becomes the connection's default virtual
    /// host; an SNI miss falls back to the listener default (the
    /// first declared server)).
    #[test]
    fn tls_sni_server_preference() {
        let cert_a = rcgen::generate_simple_self_signed(vec!["sni-a.local".to_string()]).unwrap();
        let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let root_a = test_root("sni-pref-a");
        let root_b = test_root("sni-pref-b");
        fs::write(root_a.join("marker.txt"), b"A-body").unwrap();
        fs::write(root_b.join("marker.txt"), b"B-body").unwrap();
        let write_cert = |name: &str, c: &rcgen::Certificate, kp: &rcgen::KeyPair| {
            let cp = Path::new("/tmp").join(format!("anginx-snipay-{}.pem", name));
            let kpath = Path::new("/tmp").join(format!("anginx-snipay-{}.key", name));
            fs::write(&cp, c.pem()).unwrap();
            fs::write(&kpath, kp.serialize_pem()).unwrap();
            (cp, kpath)
        };
        let (ca, ka) = write_cert("a", &cert_a.cert, &cert_a.key_pair);
        let (cb, kb) = write_cert("b", &cert_b.cert, &cert_b.key_pair);
        // shared listener: both vhosts declare the pre-bound address — one
        // listener group (a `:0` declaration per server would split them
        // onto independent listeners)
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.addr;
        let server = |names: Vec<&str>, root: PathBuf, cert: PathBuf, key: PathBuf| ServerConfig {
            sub_filter: Default::default(),
            if_modified_since: None,
            listen: addr,
            fastcgi: Default::default(),
            server_name: names.into_iter().map(String::from).collect(),
            default_server: false,
            root,
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: true,
            reuseport: false,
            ssl_certificate: Some(cert),
            ssl_certificate_key: Some(key),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        // declaration order: B first (no name → listener default) + A second (SNI-hit target)
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![
                server(vec![], root_b.clone(), cb, kb),
                server(vec!["sni-a.local"], root_a.clone(), ca, ka),
            ],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_with_listener(config, listener);

        // custom SNI client (cf. tls_client — ServerName parameterized)
        let tls_client_sni = |sni: &str| -> (std::net::TcpStream, rustls::ClientConnection) {
            let stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
                .with_no_client_auth();
            let client = rustls::ClientConnection::new(
                Arc::new(cfg),
                rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap(),
            )
            .unwrap();
            (stream, client)
        };

        let req = b"GET /marker.txt HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n";

        // SNI hit → Host-miss requests go to A (SNI server preference)
        let (mut stream, mut client) = tls_client_sni("sni-a.local");
        let (status, body) = tls_exchange(&mut stream, &mut client, req);
        assert_eq!(status, 200);
        assert_eq!(body, b"A-body", "SNI 命中 server 应为默认");

        // SNI miss → listener default (first declaration B)
        let (mut stream, mut client) = tls_client_sni("other.local");
        let (status, body) = tls_exchange(&mut stream, &mut client, req);
        assert_eq!(status, 200);
        assert_eq!(body, b"B-body", "SNI 未命中 → listener 默认");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(root_a);
        let _ = fs::remove_dir_all(root_b);
        let _ = fs::remove_file("/tmp/anginx-snipay-a.pem");
        let _ = fs::remove_file("/tmp/anginx-snipay-a.key");
        let _ = fs::remove_file("/tmp/anginx-snipay-b.pem");
        let _ = fs::remove_file("/tmp/anginx-snipay-b.key");
    }

    /// Cross-listener SNI is scoped (cf. ngx_http_ssl_servername searching
    /// `hc->addr_conf->virtual_names`): a connection on one TLS listener
    /// never selects another listener's server — neither the virtual host
    /// nor its certificate (the resolver is per-listener too).
    #[test]
    fn cross_listener_tls_sni_scoped() {
        let cert_b0 = rcgen::generate_simple_self_signed(vec!["b0.local".to_string()]).unwrap();
        let cert_a1 = rcgen::generate_simple_self_signed(vec!["a1.local".to_string()]).unwrap();
        let root_b0 = test_root("xssl_b0");
        let root_a1 = test_root("xssl_a1");
        fs::write(root_b0.join("marker.txt"), b"B0-body").unwrap();
        fs::write(root_a1.join("marker.txt"), b"A1-body").unwrap();
        let write_cert = |name: &str, c: &rcgen::Certificate, kp: &rcgen::KeyPair| {
            let cp = Path::new("/tmp").join(format!("anginx-xssl-{}.pem", name));
            let kpath = Path::new("/tmp").join(format!("anginx-xssl-{}.key", name));
            fs::write(&cp, c.pem()).unwrap();
            fs::write(&kpath, kp.serialize_pem()).unwrap();
            (cp, kpath)
        };
        let (cb0, kb0) = write_cert("b0", &cert_b0.cert, &cert_b0.key_pair);
        let (ca1, ka1) = write_cert("a1", &cert_a1.cert, &cert_a1.key_pair);
        let server = |names: Vec<&str>, root: PathBuf, cert: PathBuf, key: PathBuf| ServerConfig {
            sub_filter: Default::default(),
            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(), // intentional: one listener per vhost
            fastcgi: Default::default(),
            server_name: names.into_iter().map(String::from).collect(),
            default_server: false,
            root,
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: true,
            reuseport: false,
            ssl_certificate: Some(cert),
            ssl_certificate_key: Some(key),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![
                server(vec!["b0.local"], root_b0.clone(), cb0, kb0),
                server(vec!["a1.local"], root_a1.clone(), ca1, ka1),
            ],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let mut srv = HttpServer::bind(config).unwrap();
        let addrs = srv.local_addrs();
        assert_eq!(addrs.len(), 2, "两个独立 TLS 监听器");
        let handle = srv.handle();
        let jh = std::thread::spawn(move || {
            srv.run().expect("server run failed");
        });

        // handshake + peer-certificate capture + request exchange
        let probe = |addr: SocketAddr, sni: &str| -> (u16, Vec<u8>, Option<Vec<u8>>) {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
                .with_no_client_auth();
            let mut client = rustls::ClientConnection::new(
                Arc::new(cfg),
                rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap(),
            )
            .unwrap();
            client.write_tls(&mut stream).unwrap();
            let mut tmp = [0u8; 4096];
            while client.is_handshaking() {
                let n = stream.read(&mut tmp).unwrap();
                assert!(n > 0, "SNI {} 握手中断", sni);
                client.read_tls(&mut &tmp[..n]).unwrap();
                client.process_new_packets().unwrap();
                client.write_tls(&mut stream).unwrap();
            }
            let cert_der = client
                .peer_certificates()
                .and_then(|p| p.first())
                .map(|c| c.as_ref().to_vec());
            let req =
                b"GET /marker.txt HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n";
            let (status, body) = tls_exchange(&mut stream, &mut client, req);
            (status, body, cert_der)
        };

        // same listener: SNI hit serves its own vhost + certificate
        let (status, body, cert) = probe(addrs[0], "b0.local");
        assert_eq!(status, 200);
        assert_eq!(body, b"B0-body", "同监听器 SNI 命中");
        assert_eq!(
            cert.as_deref(),
            Some(cert_b0.cert.der().as_ref()),
            "同监听器证书"
        );

        // cross-listener: SNI names listener 1's server — must not hijack
        // the virtual host nor leak its certificate
        let (status, body, cert) = probe(addrs[0], "a1.local");
        assert_eq!(status, 200);
        assert_eq!(
            body, b"B0-body",
            "跨监听器 SNI 不应劫持 server（应回落本监听器默认）"
        );
        assert_eq!(
            cert.as_deref(),
            Some(cert_b0.cert.der().as_ref()),
            "跨监听器 SNI 不应泄漏他监听器证书"
        );

        // positive control on listener 1
        let (status, body, cert) = probe(addrs[1], "a1.local");
        assert_eq!(status, 200);
        assert_eq!(body, b"A1-body");
        assert_eq!(
            cert.as_deref(),
            Some(cert_a1.cert.der().as_ref()),
            "监听器 1 证书"
        );

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root_b0);
        let _ = fs::remove_dir_all(&root_a1);
        let _ = fs::remove_file("/tmp/anginx-xssl-b0.pem");
        let _ = fs::remove_file("/tmp/anginx-xssl-b0.key");
        let _ = fs::remove_file("/tmp/anginx-xssl-a1.pem");
        let _ = fs::remove_file("/tmp/anginx-xssl-a1.key");
    }
}

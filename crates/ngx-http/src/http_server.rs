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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use io_uring::opcode;
use io_uring::types::{Fd, Timespec};
use libc::{signalfd_siginfo, sockaddr, sockaddr_storage, socklen_t};

#[cfg(target_os = "linux")]
use rustls::ServerConnection;

use ngx_core::slab::{Cookie, Slab};
use ngx_event::listener::{from_sockaddr, to_sockaddr, Listener};
use ngx_event::ring::EventLoop;
use ngx_event::signal::SignalWatcher;
use ngx_event::timer::{one_shot, timespec};

use crate::chunked::{decode_chunked, ChunkDecoder, ChunkedError};
use crate::config;
use crate::config::{
    ErrorPageConfig, HttpConfig, LocationKind, ProxyPassConfig, ProxyTimeouts, ServerConfig,
    UpstreamServer,
};
use crate::h2::{H2Conn, H2Event, StreamPriority, PREFACE};
use crate::modules::{
    default_registry, FilterCtx, LogCtx, ModuleRegistry, Phase, PhaseCtx, PhaseOutcome, ProxyPlan,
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

/// Heartbeat period (stop check + ring liveness probe).
const HEARTBEAT_MS: u64 = 100;

/// Base count of persistent tasks (heartbeat/signal — baseline for
/// connection counting; accept tasks are counted dynamically per
/// listener, see active_connections)
const PERSISTENT_TASKS_BASE: usize = 2;

/// user_data marker bit (bit 63) of the keepalive idle-timeout SQE.
/// Cookie = generation<<32 | index — bit 63 is free while the
/// generation < 2^31 (a slab slot would need 2^31 reuses to overflow,
/// unreachable in practice). Mirrors ngx_http_keepalive's
/// ngx_add_timer(r->connection, ...) idle timer.
const KA_TIMEOUT_BIT: u64 = 1 << 63;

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

// ---- slab 任务 ----

// Conn 变体 ~384B（RequestParser 内含 Vec 组）：slab 存 Arc 堆对象，
// Task 本体不上栈热点路径；差异可接受，不再 box parser。
#[allow(clippy::large_enum_variant)]
enum Task {
    /// accept task (carries the listener index — basis for chained
    /// registration across multiple listeners and TLS grouping)
    Accept(usize),
    Heartbeat,
    Signal(SignalTask),
    Conn(HttpConn),
    /// h2 proxy stream task (mirrors ngx_http_v2's stream → upstream
    /// binding — an independent slab task carrying a per-connection
    /// upstream state machine, borrowing the client fd for writes)
    H2Stream(Box<H2ProxyStream>),
}

/// h2 connection-level proxy shared state (coordination between the
/// conn task and stream tasks: single active stream + queue + deferred
/// frame buffer under the single-writer discipline).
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
    /// Abort signal (RST_STREAM / connection close — checked at every
    /// operation entry point of stream tasks)
    abort: Arc<AtomicBool>,
    /// Queued proxy requests (fully resolved elements — the next
    /// stream task continues directly from them)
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
}

impl H2Shared {
    fn new() -> Self {
        H2Shared {
            busy: false,
            active: 0,
            client_fd: -1,
            remote_addr: String::new(),
            abort: Arc::new(AtomicBool::new(false)),
            queue: VecDeque::new(),
            pending_frames: Vec::new(),
            lead_frames: Vec::new(),
            tls: None,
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
        // 可跑判定：dependency == 0 或不在队列中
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
        // 选中项前移取出（其余保持到达序——同权先到者索引小）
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
}

/// Elements of a queued h2 proxy request.
struct H2Queued {
    stream_id: u32,
    req: ParsedRequest,
    pass: ProxyPassConfig,
    upstream_uri: Vec<u8>,
    timeouts: ProxyTimeouts,
    /// Retry policy (cf. ngx_http_upstream_next classes — gates
    /// connect-level address failover on the DNS path)
    retry: config::NextUpstreamPolicy,
    body: Vec<u8>,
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
}

/// h2 proxy stream task (mirrors ngx_http_v2's stream →
/// ngx_http_upstream binding; a scoped implementation of the deviation
/// fix).
///
/// Deviation notes (docs/user-guide.md §8):
/// - Single active stream + queue (nginx runs concurrent upstreams
///   across streams)
/// - DATA ignores the send window (16384-byte frame chunking is always
///   legal; over-window risk deferred to later work)
struct H2ProxyStream {
    shared: Arc<Mutex<H2Shared>>,
    stream_id: u32,
    req: ParsedRequest,
    /// Upstream state machine (**Box**: stable address of timeout_ts —
    /// SQE reference discipline)
    upstream: Box<ProxySession>,
    /// Remaining resolved addresses for connect-level failover (cf.
    /// round_robin's naddrs peer budget — multi-address = multi-peer;
    /// a connect failure retries the next address before 502)
    dns_candidates: Vec<SocketAddr>,
    /// Retry policy (cf. ngx_http_upstream_next — the `error` class
    /// gate for connect-level address failover; `off` disables it)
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
    /// Upstream read buffer (stable Box address)
    read_buf: Box<UnsafeCell<[u8; READ_BUF_CAP]>>,
    /// LOG phase dependencies (registry clone + config)
    registry: ModuleRegistry,
    config: Arc<HttpConfig>,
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

// SAFETY（thread confinement）：同 echo server——对象经 spawn 移入事件
// 循环线程后不再跨线程共享；UnsafeCell 字段仅在事件循环线程访问。
unsafe impl Send for HttpConn {}
unsafe impl Sync for HttpConn {}
// h2 流任务：单线程事件循环模型（UnsafeCell 经 slab cookie 世代
// 纪律约束——对照 HttpConn 同型声明）
unsafe impl Send for H2ProxyStream {}
unsafe impl Sync for H2ProxyStream {}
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
            // 无待喂数据即退出（等下一个网络 CQE；wants_read 为真时
            // 空转会造成死循环——对照 read_tls 只在有数据时推进）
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
    /// literal host = 1; a reused dead-connection failure bumps it by
    /// 1 on the caller side — cf. ngx_http_upstream_next line 4413,
    /// peer.cached → tries++)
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
    /// re-armed per phase at each operation registration — cf. the cap
    /// semantics between two adjacent operations)
    timeouts: ProxyTimeouts,
    /// Timespec for the Timeout SQE (**on the heap**: the SQE
    /// references its address and the kernel reads it while
    /// processing). UnsafeCell discipline: rewriting across phases may
    /// race with the old SQE's kernel read — the old SQE's CQE
    /// user_data is already generation-invalidated (a phase switch
    /// re-inserts immediately), dispatch ignores it, and the
    /// consequence is harmless (cf. read_buf's no-alias discipline).
    timeout_ts: UnsafeCell<Timespec>,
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
            // 对照 ngx_close_connection（上游连接）
            unsafe {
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

/// Upstream response header-block end search (mirrors
/// ngx_http_parse_header_line's line-scanning semantics): scan line by
/// line from `from`; on a blank line, return the header-block end
/// position (including the blank line's terminator); CRLF/LF mixed
/// variants both accepted; no complete blank line → None.
fn find_header_end(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    loop {
        // 本行行尾（'\n' 位置）
        let p = buf[i..].iter().position(|&b| b == b'\n')?;
        let line_end = i + p;
        // 行内容尾（剥离 CR）
        let mut content_end = line_end;
        if content_end > i && buf[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        if content_end == i {
            // 空行 → 头块结束（含本行行尾）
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
    /// Accepting listener index (multi-listener — default-server
    /// criterion, cf. nginx's per-addr_conf virtual-server default).
    /// Set by on_accept.
    listener_idx: usize,
    /// keepalive idle waiting (mirrors ngx_http_keepalive's idle timer
    /// semantics: set only during the idle-wait period — cleared as
    /// soon as request activity occurs)
    ka_idle: bool,
    /// Idle timeout timespec (**stable Box heap** — SQE reference
    /// discipline; the kernel copies the content at submission, see
    /// the timer.rs comment)
    ka_ts: Option<Box<Timespec>>,
    /// Idle timeout duration (taken at accept time from the listener's
    /// default server effective_keepalive_timeout — deviation:
    /// Host-routed server/location-level overrides do not participate;
    /// cf. nginx's per-request loc_conf, deferred to later work)
    ka_timeout: Duration,
    state: ConnState,
    /// Read target buffer. No-alias discipline: the state machine does
    /// not access it while the Read SQE is in flight. On the heap
    /// (Box): shrinks the slab Task variant size (clippy
    /// large_enum_variant).
    read_buf: Box<UnsafeCell<[u8; READ_BUF_CAP]>>,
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
            listener_idx: 0,
            ka_idle: false,
            ka_ts: None,
            ka_timeout: crate::config::DEFAULT_KEEPALIVE_TIMEOUT,
            state: ConnState::Reading,
            read_buf: Box::new(UnsafeCell::new([0u8; READ_BUF_CAP])),
            parser: RequestParser::new(),
            write_buf: Vec::new(),
            write_off: 0,
            keep_alive: false,
            log_line: None,
            pending_request: None,
            body_left: 0,
            pending_plan: None,
            pending_resp: None,
            proxy_body_store: false,
            body_buf: Vec::new(),
            chunked_body: false,
            body_limit: 0,
            pipeline_buf: Vec::new(),
            proxy: None,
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
        // h2 流任务中止（连接关闭 → 在途 proxy 流不再写 client fd）
        if let Some(sh) = &self.h2_shared {
            sh.lock()
                .unwrap_or_else(|e| e.into_inner())
                .abort
                .store(true, Ordering::Relaxed);
        }
        // 流式文件 fd 关闭（对照 ngx_http finalize 的资源清理）
        if let Some(f) = self.file_sess.take() {
            unsafe {
                libc::close(f.fd);
            }
        }
        // TLS close_notify（对照 ngx_ssl_shutdown / SSL_shutdown 优雅
        // 关闭）：alert 记录入队 → write_tls 产出 → best-effort 写 fd
        // （非阻塞 fd：EAGAIN/短写容忍——nginx 亦不保证送达）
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
        // 对照 ngx_close_connection：fd 随对象销毁关闭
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
        // 管道对随会话销毁（对照 ngx_close_file 的资源清理；take/
        // drop 路径统一收口）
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
            timeout_ts: UnsafeCell::new(unsafe { mem::zeroed() }),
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
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        // 空闲上游连接随服务器销毁关闭（对照连接清理路径）
        for fds in self.upstream_pool.values() {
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
            continue; // 已是标志 server；ephemeral 声明独立不交叉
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

impl HttpServer {
    /// Bind all listen addresses (deduplicated, in server declaration
    /// order — mirrors the listening array of
    /// ngx_open_listening_sockets; multiple servers on one address
    /// share a socket, distinguished by Host/SNI routing).
    pub fn bind(config: Arc<HttpConfig>) -> io::Result<Self> {
        let mut addrs: Vec<SocketAddr> = Vec::new();
        for s in &config.servers {
            // 同地址多 server 共享 socket（Host/SNI 路由）；:0 为
            // ephemeral（每次声明独立 socket——测试场景）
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
        // DNS 解析线程（对照 ngx_resolver 的简化单线程）：配置了
        // `resolver` 指令 → UDP 查询（ngx_resolver.c 子集，
        // crates/ngx-http/src/dns.rs）承载于后台；未配置 → 系统
        // 解析器 getaddrinfo 兜底（偏差记录：nginx 对动态名无
        // resolver 时报 "no resolver defined"，本项目保留系统
        // 解析兼容）。偏差记录：resolver 指令组三级可解析，执行
        // 采用 http(main) 级配置快照（nginx per-conf resolver
        // 实例的简化——单 worker 线程）。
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
                    // 全地址收集（对照 ngx_resolver 多地址语义——
                    // 首地址截断由 DnsCache 轮询取代）；TTL =
                    // `valid=` 覆盖或响应记录 TTL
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
                        break; // server 已 drop
                    }
                }
            })
            .map_err(|e| io::Error::other(format!("dns thread: {}", e)))?;

        let ring = EventLoop::new()?;
        let mut slab = Slab::new();
        let heartbeat_cookie = slab.insert(Task::Heartbeat);

        // 信号任务：signalfd + 读缓冲（对照 ngx_signal_process 读循环）
        let watcher = SignalWatcher::new(&WORKER_SIGNAL_SET)?;
        let signal_cookie = slab.insert(Task::Signal(SignalTask {
            watcher,
            info: UnsafeCell::new(unsafe { mem::zeroed() }),
        }));

        // access log 打开（对照 ngx_http_log_module 的 log 打开；
        // 失败宽容：warn 并禁用，服务器继续运转）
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

        // upstream 加权轮询调度状态（对照 ngx_http_upstream_round_robin
        // 初始化：effective_weight = weight，current_weight = 0）
        let rr_state: Vec<RrGroup> = config
            .upstreams
            .iter()
            .map(|u| RrGroup::new(&u.servers))
            .collect();
        // 对等健康状态初始化（全可用起点——对照 round_robin peer
        // fails=0/available=1）
        let peer_health: Vec<Vec<PeerHealth>> = config
            .upstreams
            .iter()
            .map(|u| vec![PeerHealth::default(); u.servers.len()])
            .collect();

        // TLS server 配置（对照 ngx_http_ssl_module：SNI 多证书选择
        // 经 [`build_sni_tls_config`]——server_name 精确/通配匹配 +
        // default 回退。加载失败宽容：warn 并明文运行——对照 nginx
        // 配置期报错，简化保持）。按 listener 归组：该地址首个
        // 声明 server 的 ssl 标志决定（listener 索引 ↔ 去重 server
        // 声明序——bind/master 构造序一致）
        let sni_config = if config.servers.iter().any(|s| s.ssl) {
            match build_sni_tls_config(&config.servers) {
                Ok(c) => Some(c),
                Err(e) => {
                    ngx_core::ngx_warn!("ssl: cannot load cert/key: {} (plaintext fallback)", e);
                    None
                }
            }
        } else {
            None
        };
        // 每 listener 默认 server 索引（对照 compute_default_server_idx）
        let default_server_idx = compute_default_server_idx(&config.servers);
        let tls_listeners: Vec<Option<Arc<rustls::ServerConfig>>> = default_server_idx
            .iter()
            .map(|&i| match config.servers[i].ssl {
                true => sni_config.clone(),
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
            noaccept: false,
            max_connections: 0,
            dns_tx,
            dns_rx: dns_rx_srv,
            dns_cache: DnsCache::new(),
            dns_seq: 0,
            dns_waiters: HashMap::new(),
            h2_dns_waiters: HashMap::new(),
            accept_cookies,
            heartbeat_cookie,
            signal_cookie,
            log_file,
            log_buf: Vec::new(),
            rr_state,
            peer_health,
            upstream_pool: HashMap::new(),
            tls_listeners,
            default_server_idx,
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
        // SNI server 偏好（对照 ngx_http_ssl_servername——SNI 命中
        // server 优先于 listener 默认）
        if let Some(i) = conn.sni_server {
            return i.min(self.config.servers.len() - 1);
        }
        self.default_server_idx
            .get(conn.listener_idx)
            .copied()
            .unwrap_or(0)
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
            // 两阶段：poll 收集 CQE（ring 可变借用结束）→ dispatch
            let events = self.ring.poll(1)?;
            for (res, ud) in events {
                self.dispatch(res, ud);
            }
        }
        self.flush_log();
        Ok(())
    }

    // ---- access log（对照 ngx_http_log_module 缓冲写语义） ----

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

    // ---- SQE 注册 ----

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
        // SAFETY: accept_ctxs 元素地址稳定（Vec 构造后无 push/realloc）
        // 且存活至 server drop。
        assert!(
            unsafe { self.ring.push(sqe) },
            "accept SQE push 失败（SQ 满？）"
        );
    }

    fn register_heartbeat(&mut self) {
        // count=0 + MULTISHOT：无限周期重复（内核自动 rearm）
        let sqe = ngx_event::timer::periodic(&self.heartbeat_ts, 0, self.heartbeat_cookie);
        // SAFETY: heartbeat_ts 为 Box 堆对象，地址稳定且存活至 server drop。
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
        // SAFETY: info 缓冲位于 slab Arc 堆对象；no-alias：Read 在途期间
        // 状态机不访问 info（on_signal 在 CQE 后才读）。
        unsafe {
            self.ring.push(sqe);
        };
    }

    fn register_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf) = match &*task {
            Task::Conn(c) => (c.fd, c.read_buf.get() as *mut u8),
            _ => return,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: read_buf 位于 HttpConn（slab Arc 堆对象）；no-alias 纪律。
        unsafe {
            self.ring.push(sqe);
        };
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
        // SAFETY: write_buf Vec 堆地址稳定；Writing 态在途期间无代码
        // 修改/重分配 write_buf（状态机保证）。
        unsafe {
            self.ring.push(sqe);
        };
    }

    // ---- proxy SQE 注册 ----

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
        // SAFETY: sockaddr 位于 slab Arc 堆对象内（地址稳定）；
        // ProxyConnecting 在途期间无代码移动/重建该对象——Connect
        // CQE 是该相位唯一出口。
        unsafe {
            self.ring.push(sqe);
        };
        // 连接超时臂（对照 proxy_connect_timeout）
        if let Some(d) = timeout {
            self.push_proxy_timeout(cookie, d);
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
        // SAFETY: req_buf 堆地址稳定；ProxySending 在途期间无修改
        // （状态机保证：CQE 后才推进 req_off/切换相位）。
        unsafe {
            self.ring.push(sqe);
        };
        // 写超时臂（对照 proxy_send_timeout：相邻两次写操作间上限）
        if let Some(d) = timeout {
            self.push_proxy_timeout(cookie, d);
        }
    }

    /// Upstream response read SQE (reuses conn.read_buf: no in-flight
    /// operation on the client fd during proxy phases — the no-alias
    /// discipline holds).
    fn register_proxy_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf) = match &*task {
            Task::Conn(c) => match c.proxy.as_ref() {
                Some(s) => (s.fd, c.read_buf.get() as *mut u8),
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
        // SAFETY: read_buf 位于 HttpConn（slab Arc 堆对象）；
        // ProxyReceiving 在途期间状态机不访问。
        unsafe {
            self.ring.push(sqe);
        };
        // 读超时臂（对照 proxy_read_timeout：相邻两次读之间上限）
        if let Some(d) = timeout {
            self.push_proxy_timeout(cookie, d);
        }
    }

    /// Timeout SQE arm for proxy phases (mirrors ngx_add_timer
    /// semantics: re-armed at every operation registration — on
    /// expiry res=-ETIME is dispatched to on_proxy_* per the current
    /// state into the 504 branch; if the operation completes first,
    /// this CQE's ud is generation-invalidated and ignored, no explicit
    /// cancel needed — cf. why ngx_del_timer can be omitted).
    fn push_proxy_timeout(&mut self, cookie: Cookie, d: Duration) {
        let ts = match self.slab.get(cookie) {
            Some(t) => match &*t {
                Task::Conn(c) => c.proxy.as_ref().map(|s| s.timeout_ts.get()),
                _ => None,
            },
            None => None,
        };
        let ts = match ts {
            Some(p) => p,
            None => return,
        };
        // SAFETY: timeout_ts 位于 Box<ProxySession> 堆（相位切换经
        // take-out-reinsert 不移动 Box 目标，地址稳定）；重臂写入与
        // 旧 SQE 内核读取的竞态后果无害（见字段注释）。
        unsafe {
            *ts = timespec(d);
            self.ring.push(one_shot(&*ts, cookie));
        };
    }

    // ---- CQE 分发 ----

    fn dispatch(&mut self, res: i32, ud: u64) {
        // keepalive 空闲超时 CQE（bit-63 标记——与 conn/proxy CQE
        // 隔离；对照 ngx_http_keepalive 的 ngx_del_timer 语义：陈旧
        // SQE 靠世代失效忽略，无需显式取消）
        if ud & KA_TIMEOUT_BIT != 0 {
            self.on_keepalive_timeout(res, ud & !KA_TIMEOUT_BIT);
            return;
        }
        // 先查类型（不可变借用），再调用 &mut self 方法（NLL 保证借用结束）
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
            FileRead,
            SpliceFile,
            SpliceSock,
            SpliceWait,
            ProxyStreamWrite,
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
                    ConnState::FileReading => Action::FileRead,
                    ConnState::SpliceFile => Action::SpliceFile,
                    ConnState::SpliceSock => Action::SpliceSock,
                    ConnState::SpliceWait => Action::SpliceWait,
                    ConnState::ProxyStreaming => Action::ProxyStreamWrite,
                },
            },
            // 陈旧 cookie（世代不匹配）：忽略
            None => return,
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
            Action::ProxyRead => self.on_proxy_read(res, ud),
            Action::FileRead => self.on_file_read(res, ud),
            Action::SpliceFile => self.on_splice_file(res, ud),
            Action::SpliceSock => self.on_splice_sock(res, ud),
            Action::SpliceWait => self.on_splice_wait(res, ud),
            Action::ProxyStreamWrite => self.on_proxy_stream_write(res, ud),
            Action::H2Stream => self.on_h2_stream(res, ud),
        }
    }

    /// keepalive idle-timeout CQE (mirrors ngx_http_keepalive's idle
    /// timer expiry → ngx_close_connection): close only if the target
    /// conn is still in the slab and idle-waiting (ka_idle); stale
    /// SQEs (request already started / connection generation changed)
    /// are ignored via generation invalidation or the ka_idle flag.
    fn on_keepalive_timeout(&mut self, res: i32, conn_cookie: Cookie) {
        if res != -libc::ETIME {
            return; // 防御：取消/异常一律忽略
        }
        // 空闲 conn 有 in-flight Read SQE（io_uring 持文件引用）——
        // 仅 close 不触发 FIN（文件引用未归零）。先 shutdown 发 FIN
        // （对照 ngx_close_connection 前 epoll_del 的等效语义：终止
        // 连接并唤醒 armed read），再 remove → drop → close。
        let fd = match self.slab.get(conn_cookie) {
            Some(t) => match &*t {
                Task::Conn(c) if c.ka_idle => Some(c.fd),
                _ => None,
            },
            None => None, // 世代失效（连接已换代/关闭）
        };
        let Some(fd) = fd else {
            return;
        };
        ngx_core::ngx_debug!("keepalive idle timeout: closing connection");
        unsafe {
            libc::shutdown(fd, libc::SHUT_RDWR);
        }
        self.slab.remove(conn_cookie); // drop → 关 fd（内核待 armed read 完成释放文件）
    }

    fn on_accept(&mut self, res: i32, ud: Cookie) {
        // listener 索引（Task::Accept(i)——链式注册与 TLS 归组判据）
        let idx = match self.slab.get(ud) {
            Some(t) => match &*t {
                Task::Accept(i) => *i,
                _ => return,
            },
            None => return,
        };
        if res < 0 {
            // 对照 ngx_event_accept 错误分支。TODO：EMFILE 退避重试
            ngx_core::ngx_error!("accept failed: {}", res);
            return;
        }

        let fd = res;
        // 排空期/noaccept 不再接受（对照 ngx_close_listening_sockets
        // 停止接受；已提交 SQE 仍会完成 → 新连接直接关闭）
        if self.draining || self.noaccept {
            unsafe {
                libc::close(fd);
            }
            return;
        }
        // single-shot 链式：立即注册同 listener 下一个 accept SQE
        self.register_accept(idx);
        // worker_connections 强制（对照 ngx_get_connection
        // "worker_connections are not enough"：accept 完成后超限 →
        // 关闭 + 告警）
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
        set_nodelay(fd); // 对照 nginx tcp_nodelay 默认 on

        let mut conn = HttpConn::new(fd, peer);
        conn.listener_idx = idx; // 受理 listener（默认 server 判据）
                                 // 空闲超时时长（listener 默认 server 的 effective 值——
                                 // 偏差：Host 路由的 server/location 级覆盖不参与）
        conn.ka_timeout = self
            .config
            .effective_keepalive_timeout(&self.config.servers[self.default_idx_for(&conn)], None);
        // TLS 连接（对照 ngx_ssl_init + 握手启动）：rustls
        // ServerConnection + TlsHandshake 状态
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

    /// Close idle connections (mirrors ngx_close_idle_connections:
    /// batch cleanup on QUIT). idle = HTTP/1 connections waiting for
    /// the next request (parser back at the request-line start, no
    /// in-flight request/response/proxy). h2 multiplexed connections
    /// are not included (deviation note: nginx's v2 idle decision is
    /// per-stream; h2 idle connections wait for the client to hang up
    /// during draining).
    fn close_idle_connections(&mut self) {
        // DNS 挂起连接直接丢弃（排空期不再续接上游）
        self.dns_waiters.clear();
        let n = self.slab.remove_if(|t| match t {
            Task::Conn(c) => {
                c.state == ConnState::Reading
                    && c.h2.is_none()
                    && c.pending_request.is_none()
                    && c.body_left == 0
                    && c.proxy.is_none()
                    && c.write_buf.is_empty()
                    && c.parser.is_idle()
            }
            _ => false,
        });
        if n > 0 {
            ngx_core::ngx_notice!("closed {} idle connections", n);
        }
    }

    fn on_heartbeat(&mut self, res: i32) {
        if res < 0 && res != -libc::ETIME {
            ngx_core::ngx_error!("heartbeat error: {}", res);
        }
        // 日志缓冲兜底 flush（对照 ngx_http_log_module 的周期 flush 语义）
        self.flush_log();
        // DNS 结果收集（对照 ngx_resolver 完成通知——心跳轮询简化）
        self.drain_dns();
        if self.stop.load(Ordering::Relaxed) {
            self.running = false;
        } else if self.draining {
            // 在途排空完成（对照 ngx_exiting 退出路径：无活跃连接）
            if self.active_connections() == 0 {
                ngx_core::ngx_notice!("worker exiting (drained)");
                self.running = false;
            }
        }
        // periodic multishot：内核自动重复，无需重注册
    }

    fn on_signal(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let sig_task = match Arc::try_unwrap(task) {
            Ok(Task::Signal(s)) => s,
            Ok(_) | Err(_) => return,
        };

        if res == mem::size_of::<signalfd_siginfo>() as i32 {
            // SAFETY: Read 已完成（CQE 收到），内核不再写 info 缓冲
            let si = unsafe { &*sig_task.info.get() };
            let signo = si.ssi_signo as libc::c_int;
            ngx_core::ngx_notice!("signal received: {}", ngx_event::signal::signal_name(signo));
            // 对照 ngx_worker_process_cycle：QUIT → 优雅停止（停止接受 +
            // 退出循环）；TERM/INT → 立即终止（ngx_terminate）；USR1 →
            // 重开日志（ngx_reopen）
            match signo {
                libc::SIGQUIT => {
                    // 优雅停止（对照 ngx_worker_process_cycle 的
                    // ngx_quit 分支：gracefully shutting down →
                    // 停止接受 + 关闭空闲连接 + 在途排空后退出）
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
                    // noaccept（对照 ngx_worker_process_cycle 的
                    // ngx_noaccept 分支：ngx_noaccepting = 1 +
                    // ngx_close_listening_sockets——停止接受，
                    // 在途连接照常服务）
                    ngx_core::ngx_notice!("noaccept");
                    self.noaccept = true;
                }
                _ => {}
            }
            // 读循环：重插入并注册下一个 Read（旧 cookie 世代+1 失效）
            let nc = self.slab.insert(Task::Signal(sig_task));
            self.register_signal(nc);
        } else if res < 0 {
            ngx_core::ngx_error!("signalfd read error: {}", res);
            // 错误路径：不重注册（服务器依赖心跳继续运转/停止）
        }
        // 其余 res（部分读，signalfd 语义下不可达）：任务丢弃
    }

    /// TLS handshake CQE (mirrors the ngx_ssl_handshake state
    /// machine; read/write SQEs share user_data — disambiguated by
    /// expecting_write).
    fn on_tls_handshake(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.tls.take().expect("tls 会话");
        if res < 0 {
            ngx_core::ngx_warn!("tls handshake io error: {}", res);
            return; // sess/conn drop → 关 fd
        }
        if res == 0 {
            // 对端关闭（握手中）：对照 ngx_closed_connection
            return;
        }
        if sess.expecting_write {
            // 写 CQE：消费已发送部分
            sess.write_off += res as usize;
            if sess.write_off >= sess.out_buf.len() {
                sess.out_buf.clear();
                sess.write_off = 0;
            }
        } else {
            // 读 CQE：客户端密文入 rustls
            let n = res as usize;
            // SAFETY: Read 已完成，内核不再写 read_buf
            let data: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
            sess.in_buf.extend_from_slice(data);
            // SNI 解析（对照 ngx_ssl_get_server_name 输入来源——首读
            // 尝试；ClientHello 分段未齐 → 下次读再试）
            if sess.sni.is_none() {
                sess.sni = parse_client_hello_sni(&sess.in_buf);
            }
        }
        let done = match sess.pump() {
            Ok(d) => d,
            Err(e) => {
                ngx_core::ngx_warn!("tls handshake error: {}", e);
                return; // drop → 关 fd
            }
        };
        if !sess.out_buf.is_empty() {
            // 未发出完的握手输出（ServerHello/Cert/Finished/ticket）
            sess.expecting_write = true;
            conn.tls = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_tls_write(nc);
            return;
        }
        sess.expecting_write = false;
        // SNI server 偏好（对照 ngx_http_ssl_servername——SNI 命中
        // server 成为该连接默认虚拟主机（Host 未命中请求回退此
        // server）；匹配序同 server_name 路由：精确 > 通配（最长
        // 后缀/前缀优先）> 正则。sess 移入前读取）
        if done {
            if let Some(name) = sess.sni.as_deref().filter(|n| !n.is_empty()) {
                let ln = name.to_lowercase();
                let refs: Vec<&[String]> = self
                    .config
                    .servers
                    .iter()
                    .map(|s| &s.server_name[..])
                    .collect();
                let mut idx = config::match_wildcard_names(&refs, &ln);
                if idx.is_none() {
                    // 正则 server_name（声明序——对照展平近似）
                    for (i, s) in self.config.servers.iter().enumerate() {
                        let hit = s.server_name.iter().any(|n| {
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
            // 握手完成 → 明文管线（Reading 态带 tls：读解密/写加密）。
            // 对照客户端 Finished 与首请求同包到达：rustls 已解密缓存
            // 明文——立即排空进管线（否则请求滞留至下一次读，客户端
            // 空闲即死锁）
            conn.state = ConnState::Reading;
            // ALPN h2 → h2 模式（对照 ngx_http_v2 握手后初始化）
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
        // take-out-modify-reinsert：旧 cookie 世代+1 失效
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };

        if res > 0 {
            // 请求活动 → 空闲等待结束（对照 ngx_http_keepalive：
            // 陈旧空闲 SQE 靠世代失效/ka_idle 标志忽略）
            conn.ka_idle = false;
            let n = res as usize;
            // SAFETY: Read 已完成，内核不再写 read_buf；n <= READ_BUF_CAP
            let raw: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
            // TLS：密文解密为明文（对照 ngx_ssl_read 读路径；握手已
            // 完成的连接此处分发明文进解析管线）
            let mut plain: Vec<u8>;
            let data: &[u8] = if let Some(tls) = conn.tls.as_mut() {
                tls.in_buf.extend_from_slice(raw);
                if let Err(e) = tls.pump() {
                    ngx_core::ngx_warn!("tls read error: {}", e);
                    return; // drop conn → 关 fd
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

            // h2c prior-knowledge 检测（对照 ngx_http_v2 的 preface
            // 校验；明文连接首块判定）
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
                        // 可能 preface 前缀：挂起等更多字节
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
                        // HTTP/1 请求：累积缓冲即完整数据
                        self.feed_read_data(conn, &buf);
                        return;
                    }
                    // 仍不足：继续等待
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
            // 对端关闭（FIN）：对照 ngx_event_closed；conn drop 关 fd
        } else {
            ngx_core::ngx_warn!("connection read error: {}", res);
        }
        // conn 在错误/drop 路径销毁；正常路径已移入 slab
    }

    /// Read-data dispatch after plaintext/ciphertext decryption
    /// (body phase / parse pipeline / proxy routing — mirrors
    /// ngx_http_request_handler's read-event handling). TLS and
    /// plaintext share it (mirrors ngx_ssl_read feeding the same
    /// pipeline after decryption).
    fn feed_read_data(&mut self, mut conn: HttpConn, data: &[u8]) {
        // body 阶段（对照 ngx_http_discard_request_body：header 完成
        // 后、响应发出前读尽 body；discard 语义：计数不存储）。
        // 此阶段所有读入字节均属 body（pipelining：超出 CL 的字节
        // 与 chunked 终止块后的超出字节均留存 pipeline_buf 待重喂
        // ——对照 keepalive handler）。
        if conn.in_body_phase() {
            // chunked body（对照 ngx_http_request_body chunked 状态机
            // ——全缓冲：累积原始字节，完成解码）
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
            // proxy：body 存储转发（对照 proxy body 转发源）；
            // static 仍为丢弃语义。
            let before = conn.body_left;
            if conn.proxy_body_store {
                let take = (data.len() as u64).min(before) as usize;
                conn.body_buf.extend_from_slice(&data[..take]);
            }
            conn.body_left = before.saturating_sub(data.len() as u64);
            if conn.body_left == 0 && before < data.len() as u64 {
                // pipelining：超出 CL 的字节 = 后续请求（留存待响应后
                // 重喂——对照 ngx_http_keepalive_handler）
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
        match feed {
            RequestFeed::NeedMore => {
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
            }
            RequestFeed::Done(req) => {
                // URI 归一化（对照 process_request_uri：请求行阶段）
                let normalized = match normalize(&req.line.uri, req.line.uri_flags) {
                    Ok(n) => n,
                    Err(_) => {
                        // %00 / .. 越界 → 400（http 级 error_page，
                        // location 未知）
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
                let path_str = String::from_utf8_lossy(&normalized).into_owned();
                let host = req
                    .header("host")
                    .map(|v| String::from_utf8_lossy(v).into_owned());
                let server = self
                    .config
                    .find_server_for(host.as_deref(), self.default_idx_for(&conn));
                let loc = self.config.find_location(server, &path_str);

                // 语义校验（header 处理期 + handler 方法）
                if let Err(mut resp) = self.validate_request(&req, server, loc) {
                    let err_pages = self.config.effective_error_pages(server, loc);
                    if !err_pages.is_empty() {
                        resp = self.apply_error_page(
                            err_pages,
                            resp,
                            req.line.version,
                            server,
                            Some(&path_str),
                        );
                    }
                    // LOG 阶段（对照 finalize：校验失败也记录）
                    let log_line = self.run_log_phase(&conn, &req, &resp);
                    self.apply_response(conn, &resp, false, log_line);
                    return;
                }

                // ==== 阶段引擎（对照 ngx_http_core_phase_engine：
                // PREACCESS → ACCESS → CONTENT 决议在请求头完成期——proxy 决策
                // 影响 body 接收模式（存储转发 vs 丢弃），对照
                // ngx_http_proxy_handler 的分派时机）====
                // keepalive_timeout 0 → 禁用 keepalive（对照 nginx
                // keepalive handler：r->keepalive 置 0 → header filter
                // 发 Connection: close、不复用连接；h2 多路复用不适用）
                let keep_alive = decide_keep_alive(&req)
                    && self.config.effective_keepalive_timeout(server, loc)
                        > std::time::Duration::ZERO;
                let remote_addr = conn.peer.ip().to_string();
                let phase_ctx = PhaseCtx {
                    req: &req,
                    normalized: &normalized,
                    http: &self.config,
                    server,
                    loc,
                    keep_alive,
                    remote_addr: &remote_addr,
                    root: server.effective_root(loc),
                    index: server.effective_index(loc),
                    etag: server.effective_etag(loc),
                    autoindex: server.effective_autoindex(loc),
                };
                let outcome = self.run_phases(&phase_ctx);
                // 决议产物存 conn（body 读尽消费——对照 ngx_http_request_t
                // 承载 content handler 决策结果的时序）
                match outcome {
                    PhaseOutcome::Proxy(plan) => conn.pending_plan = Some(plan),
                    PhaseOutcome::Response(resp) => conn.pending_resp = Some(resp),
                    PhaseOutcome::Next => {
                        // 无内容模块命中（如 static 被移除后的注册表）→
                        // 404（对照阶段引擎无 handler 语义）
                        conn.pending_resp = Some(error_page(req.line.version, 404, keep_alive));
                    }
                }
                let is_proxy = conn.pending_plan.is_some();

                // body 阶段入口（对照 CL 校验通过后 discard 时机）：
                // 本 chunk 剩余字节（consumed 偏移后）属 body 起始
                if let Some(cl) = content_length_of(&req) {
                    if cl > 0 {
                        let start = consumed.min(data.len());
                        let rest = (data.len() - start) as u64;
                        // pipelining：超出 CL 的字节 = 后续请求（留存
                        // 待重喂——对照 ngx_http_keepalive_handler）
                        if rest > cl {
                            conn.pipeline_buf
                                .extend_from_slice(&data[start + cl as usize..]);
                        }
                        // proxy：存储转发；static：丢弃（语义）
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
                // chunked body 阶段（对照 ngx_http_read_client_request_body
                // 的 chunked 分支；全缓冲：原始字节累积、完成解码）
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
                // pipelining（对照 nginx 同段批量语义）：请求 1 头后
                // 尾字节 = 请求 2 起始——留存至 keepalive 转换重喂
                if data.len() > consumed {
                    conn.pipeline_buf.extend_from_slice(&data[consumed..]);
                }
                conn.pending_request = Some(req);
                self.body_complete(conn);
            }
            RequestFeed::Err(e) => {
                ngx_core::ngx_warn!("request parse error: {:?}", e);
                let mut resp = self.parse_error_response(&e);
                // error_page：解析失败时 location 未知 → 仅 http 级
                // 配置生效，server 取默认（简化，对照 nginx
                // 解析错误走默认 server 主 location 的近似）
                if !self.config.error_pages.is_empty() {
                    let server = &self.config.servers[0];
                    resp = self.apply_error_page(
                        &self.config.error_pages,
                        resp,
                        HttpVersion::HTTP_1_1,
                        server,
                        None, // 解析失败：原 URI 未知 → @name 回退内置页
                    );
                }
                self.apply_response(conn, &resp, false, None);
            }
        }
    }

    // ---- HTTP/2（对照 src/http/v2/ngx_http_v2.c 子集） ----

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
                    // 不足 24 字节且仍是前缀：等更多字节
                    conn.h2_pre = buf;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_read(nc);
                } else {
                    ngx_core::ngx_warn!("tls h2: invalid preface");
                    // drop conn → 关 fd
                }
            }
            Err(_) => {
                ngx_core::ngx_warn!("tls h2: invalid preface");
                // drop conn → 关 fd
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
        // 首 feed（SETTINGS 产出次）：流任务接管时 SETTINGS 必须
        // 先于流帧上线（RFC 7540 §6.5）→ lead_frames 通道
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
        // 延迟 spawn（SETTINGS 先行——lead_frames 填充后再建流任务）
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
                    match self.serve_h2_request(
                        &conn,
                        method,
                        &path,
                        authority.as_deref(),
                        headers,
                        &body,
                    ) {
                        H2ReqOutcome::Response(resp, req) => {
                            // LOG 阶段（对照 NGX_HTTP_LOG_PHASE；偏差：
                            // 响应构造即记录——对照 HTTP/1 路径写完成后记录）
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
                            // 流任务接管（独立 slab 流任务；TLS-h2 经
                            // H2Shared.tls 共享 rustls——流任务代写时
                            // 加密）——spawn 延迟至帧处置后；优先级快照
                            //（对照 ngx_http_v2_node_t 调度输入）
                            let priority = conn
                                .h2
                                .as_ref()
                                .and_then(|h| h.stream_priority(stream_id))
                                .unwrap_or_default();
                            if let Some(d) = self.dispatch_h2_proxy(
                                &mut conn,
                                H2Queued {
                                    stream_id,
                                    req,
                                    pass,
                                    upstream_uri,
                                    timeouts,
                                    retry,
                                    body,
                                    priority,
                                },
                            ) {
                                deferred.push(d);
                            }
                        }
                    }
                }
                H2Event::StreamReset(id) => {
                    // 中止对应流（活跃 → abort 信号；排队 → 移除）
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
                    // GOAWAY 已入 frames（feed 内产出）
                }
            }
        }
        let closed = conn.h2.as_ref().map(|h| h.is_closed()).unwrap_or(false);
        if frames.is_empty() {
            if closed {
                return; // 关连接（drop）
            }
            for (shared, q) in deferred {
                self.spawn_h2_stream(shared, q);
            }
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_read(nc);
            return;
        }
        // 单写者纪律：proxy 流任务活跃期帧延迟（流任务代刷——
        // h2 帧可交错，字节级单写者保证帧完整性）
        if let Some(sh) = &conn.h2_shared {
            let busy = sh.lock().unwrap_or_else(|e| e.into_inner()).busy;
            if busy {
                let mut sh = sh.lock().unwrap_or_else(|e| e.into_inner());
                if first_feed {
                    // SETTINGS 先行通道（流任务首写前代刷）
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
        // ?args 切分（对照请求行 args 语义）
        let (uri_part, args) = match path.iter().position(|&b| b == b'?') {
            Some(p) => (&path[..p], Some(path[p + 1..].to_vec())),
            None => (path, None),
        };
        let flags = UriFlags {
            complex: uri_part.contains(&b'.') || uri_part.contains(&b'#'),
            quoted: uri_part.contains(&b'%'),
            plus: uri_part.contains(&b'+'),
        };
        // :authority → Host 头（对照 ngx_http_v2 的 authority 处理）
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
        // server 选择先行（对照 ngx_http_v2：头齐 → 虚拟 server 选择
        // → 请求处理；错误页用选定 server 的 error_page 继承）
        let host = req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let server = self
            .config
            .find_server_for(host.as_deref(), self.default_idx_for(conn));
        let orig_uri = String::from_utf8_lossy(&req.line.uri).into_owned();
        let err_resp = |status| -> HttpResponse {
            let mut resp = error_page(version, status, false);
            if !self.config.error_pages.is_empty() {
                resp = self.apply_error_page(
                    &self.config.error_pages,
                    resp,
                    version,
                    server,
                    Some(&orig_uri),
                );
            }
            resp
        };

        // URI 归一化（对照 process_request_uri）
        let normalized = match normalize(uri_part, flags) {
            Ok(n) => n,
            Err(_) => return H2ReqOutcome::Response(err_resp(400), req),
        };
        let path_str = String::from_utf8_lossy(&normalized).into_owned();
        let loc = self.config.find_location(server, &path_str);

        // 语义校验（对照 HTTP/1 路径时序）
        if let Err(resp) = self.validate_request(&req, server, loc) {
            return H2ReqOutcome::Response(err_resp(resp.status), req);
        }
        // 阶段引擎（对照 HTTP/1 时序；proxy 计划 → 流任务接管
        // ——独立 slab 流任务承载）
        let keep_alive = decide_keep_alive(&req);
        let remote_addr = conn.peer.ip().to_string();
        let phase_ctx = PhaseCtx {
            req: &req,
            normalized: &normalized,
            http: &self.config,
            server,
            loc,
            keep_alive,
            remote_addr: &remote_addr,
            root: server.effective_root(loc),
            index: server.effective_index(loc),
            etag: server.effective_etag(loc),
            autoindex: server.effective_autoindex(loc),
        };
        let outcome = self.run_phases(&phase_ctx);
        let plan = match outcome {
            PhaseOutcome::Proxy(plan) => {
                // body 已在事件里全量交付（h2 请求体缓冲语义）——
                // 流任务转发源
                return H2ReqOutcome::Proxy {
                    pass: plan.pass,
                    upstream_uri: plan.upstream_uri,
                    timeouts: plan.timeouts,
                    retry: plan.retry,
                    req,
                    body: body.to_vec(),
                };
            }
            PhaseOutcome::Response(r) => r,
            // 无内容模块命中（注册表增删后果）→ 404
            PhaseOutcome::Next => error_page(version, 404, keep_alive),
        };
        // 后处理链（error_page → 过滤器 → HEAD；LOG 阶段由调用方执行
        // ——h2 响应构造即记录，偏差）
        let resp = self.postprocess_response(&req, plan, self.default_idx_for(conn));
        // 流式文件 → 物化为全量 body（偏差记录：h2 流式发送留后续；
        // 帧构造需全量 body）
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
        // TLS：帧明文入 rustls 发送队列 → write_tls 加密（对照
        // apply_response 的 TLS 分支——复用同型逻辑）
        if let Some(tls) = conn.tls.as_mut() {
            tls.out_buf.clear();
            tls.write_off = 0;
            {
                let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                {
                    let mut w = rs.writer();
                    let _ = std::io::Write::write_all(&mut w, &conn.write_buf);
                }
                // write_tls 产出记录（对照 ngx_ssl_write 的加密段）
                let r = rs.write_tls(&mut tls.out_buf);
                if r.is_err() {
                    ngx_core::ngx_warn!("tls write error: {}", r.err().unwrap());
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
        let task = match self.slab.remove(cookie) {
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
                // 流式文件续读（对照 ngx_http output filter chain 的
                // 读循环：写完成 → 下一块文件读）
                if let Some(f) = &conn.file_sess {
                    // remaining 尽后仍需一次 EOF 读触发 gzip 尾注
                    // （对照 deflate 收尾时序）
                    if f.remaining > 0 || (f.gzip.is_some() && !f.gz_done) {
                        if f.splice.is_some() {
                            // splice 链启动（文件 → 管道首块）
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
            } else {
                // 部分写：余量重提交（对照 ngx_writev_chain 循环）
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_write(nc);
            }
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
        // SAFETY: out_buf 堆地址稳定；TlsHandshake 在途期间无修改
        // （状态机保证）。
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

    // ---- chunked 请求体（对照 ngx_http_request_body chunked 分支） ----

    /// chunked body advance: accumulation over-limit check +
    /// full-buffer decoding (on completion body_buf is replaced by
    /// the decoded bytes — mirrors proxy_request_buffering's default
    /// -on decode-and-forward semantics).
    fn advance_chunked(&self, conn: &mut HttpConn) -> ChunkedOutcome {
        if conn.body_buf.len() as u64 > conn.body_limit {
            return ChunkedOutcome::TooLarge;
        }
        match decode_chunked(&conn.body_buf) {
            Ok((decoded, consumed)) => {
                // pipelining：终止块后的超出字节 = 后续请求（留存
                // pipeline_buf 待响应后重喂——对照
                // ngx_http_keepalive_handler；偏差已修复）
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
        let server = self.config.find_server_for(host.as_deref(), default_idx);
        let orig = conn
            .pending_request
            .as_ref()
            .map(|r| String::from_utf8_lossy(&r.line.uri).into_owned());
        let mut resp = error_page(version, status, false);
        if !self.config.error_pages.is_empty() {
            resp = self.apply_error_page(
                &self.config.error_pages,
                resp,
                version,
                server,
                orig.as_deref(),
            );
        }
        self.apply_response(conn, &resp, false, None);
    }

    /// Response-write completion finalize (mirrors
    /// ngx_http_log_handler + the keepalive handler): access log
    /// record → keepalive transition (request-cycle reset +
    /// pipelining re-feed) or close. Connections are not reused
    /// while draining (mirrors ngx_exiting finalizing through
    /// ngx_http_close_connection).
    fn finish_response(&mut self, mut conn: HttpConn) {
        // 响应完整发出 → access log（对照 ngx_http_log_handler
        // 在请求 finalize 阶段记录的时机）
        if let Some(line) = conn.log_line.take() {
            self.log_line_to_buf(&line);
        }
        // 写完成 → keepalive 决策（对照 ngx_http_keepalive_handler）
        if conn.keep_alive && !self.draining {
            conn.write_buf.clear();
            conn.write_off = 0;
            // TLS：待发消息（rare 多 record 场景）先排空再转读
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
            // keepalive 下一请求：重置解析管线
            // （对照 ngx_http_set_keepalive：请求周期重建）
            conn.parser = RequestParser::new();
            // 请求周期残留清理（对照 r 重建：pending body/proxy
            // 状态不得跨请求——proxy 无 body 路径会留
            // pending_request）
            conn.pending_request = None;
            conn.proxy_body_store = false;
            conn.body_buf.clear();
            conn.body_left = 0;
            conn.chunked_body = false;
            conn.body_limit = 0;
            // 流式文件会话收尾（EOF 路径已关 fd；此处防御性清理）
            if let Some(f) = conn.file_sess.take() {
                unsafe {
                    libc::close(f.fd);
                }
            }
            // pipelining 重喂（对照 ngx_http_keepalive_handler：
            // finalize 后继续读下一请求）：前一请求同段尾字节
            // 已在解析期留存
            if !conn.pipeline_buf.is_empty() {
                let buf = std::mem::take(&mut conn.pipeline_buf);
                self.feed_read_data(conn, &buf);
                return;
            }
            // 空闲等待 → 定时器启动（对照 ngx_http_keepalive 的
            // ngx_add_timer：超时关闭空闲连接）。timespec 置 Box 堆
            // （SQE 引用纪律；内核提交时复制内容）
            conn.ka_idle = true;
            match conn.ka_ts.as_mut() {
                Some(ts) => **ts = timespec(conn.ka_timeout),
                None => conn.ka_ts = Some(Box::new(timespec(conn.ka_timeout))),
            }
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_read(nc);
            // 空闲超时 SQE（bit-63 标记——dispatch 隔离路由）
            let ts_ptr = match self.slab.get(nc) {
                Some(t) => match &*t {
                    Task::Conn(c) => c.ka_ts.as_ref().map(|b| &**b as *const Timespec),
                    _ => None,
                },
                None => None,
            };
            if let Some(ts) = ts_ptr {
                let sqe = one_shot(unsafe { &*ts }, nc | KA_TIMEOUT_BIT);
                // SAFETY: ka_ts 位于 slab Arc 堆（conn 空闲期存活至
                // 请求到达/超时——内核提交时已复制 timespec）
                unsafe {
                    self.ring.push(sqe);
                };
            }
        }
        // else: 关闭（conn drop 关 fd）
    }

    /// Streamed file-read CQE (mirrors the ngx_http output filter
    /// chain's read loop): res > 0 → chunk into the write pipeline;
    /// res == 0 (EOF) → finalize; < 0 → warn and close.
    fn on_file_read(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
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
            // SAFETY: Read CQE 已完成（内核写毕），缓冲可读。
            let chunk: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
            f.offset += n as u64;
            f.remaining -= n as u64;
            let out = match f.gzip.as_mut() {
                Some(gz) => match gz.feed(chunk) {
                    Ok(o) => o,
                    Err(e) => {
                        ngx_core::ngx_warn!("gzip feed failed: {}", e);
                        return; // conn drop：关客户端 + 文件 fd
                    }
                },
                None => chunk.to_vec(),
            };
            if out.is_empty() && f.remaining > 0 {
                // 压缩内部缓冲未满 → 无输出：续读下一块（对照
                // deflate 的 Z_OK 无产出分支）
                conn.state = ConnState::FileReading;
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_file_read(nc);
                return;
            }
            conn.write_buf = out;
            self.commit_write(conn);
        } else if res == 0 {
            // EOF：关 fd →（gzip 时先排尾注块）响应收尾
            if let Some(mut f) = conn.file_sess.take() {
                unsafe {
                    libc::close(f.fd);
                }
                if let Some(mut gz) = f.gzip.take() {
                    match gz.finish() {
                        Ok(trailer) if !trailer.is_empty() => {
                            // 尾注（含终止块）发送完毕 → on_write →
                            // finish_response（file_sess 已清）
                            conn.write_buf = trailer;
                            self.commit_write(conn);
                            return;
                        }
                        // 空尾注：直接收尾（file_sess 已清）
                        Ok(_) => {}
                        Err(e) => ngx_core::ngx_warn!("gzip finish failed: {}", e),
                    }
                }
            }
            self.finish_response(conn);
        } else {
            ngx_core::ngx_warn!("file read error: {}", res);
            // conn drop：关客户端 fd + 文件 fd（Drop 清理）
        }
    }

    /// splice file → pipe CQE (mirrors ngx_output_chain's splice
    /// read stage): res > 0 → record the piped byte count → pipe →
    /// client stage; res == 0 (file exhausted) → finalize; < 0 →
    /// warn and close.
    fn on_splice_file(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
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
            // 文件尽（短文件/正常尾块）：关文件 fd → 收尾（管道内
            // 余量——单块序列化下入管即已排空）
            if let Some(f) = conn.file_sess.take() {
                unsafe {
                    libc::close(f.fd);
                }
            }
            self.finish_response(conn);
        } else {
            ngx_core::ngx_warn!("splice file error: {}", res);
            // conn drop：关客户端 + 文件 + 管道 fd
        }
    }

    /// splice pipe → client CQE: res > 0 → advance the counters
    /// (exhausted → finalize); -EAGAIN → wait for POLLOUT; other
    /// negative values → warn and close.
    fn on_splice_sock(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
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
                // 体尽：关文件 fd + 会话（管道随 drop）→ 收尾
                if let Some(f) = conn.file_sess.take() {
                    unsafe {
                        libc::close(f.fd);
                    }
                }
                self.finish_response(conn);
                return;
            }
            // 下一块：文件 → 管道（管道已排空——单块序列化）
            conn.state = ConnState::SpliceFile;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_splice_file(nc);
        } else if res == -libc::EAGAIN {
            // 客户端满缓冲 → POLLOUT 等待（对照 ngx_retry_write 语义）
            conn.state = ConnState::SpliceWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_splice_wait(nc);
        } else {
            ngx_core::ngx_warn!("splice sock error: {}", res);
            // conn drop：关全部 fd
        }
    }

    /// splice POLLOUT wait CQE: writable → retry the pipe →
    /// client stage.
    fn on_splice_wait(&mut self, res: i32, cookie: Cookie) {
        if res <= 0 {
            return; // 异常/关闭 → 状态保持（后续清理走 drop）
        }
        let task = match self.slab.remove(cookie) {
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
        // off_in = -1：fd 当前位置（会话建立期 lseek 定位——对照
        // splice(2) off NULL 语义）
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
        let sqe = opcode::PollAdd::new(Fd(fd), libc::POLLOUT as u32)
            .build()
            .user_data(cookie);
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
                // 读长上限 = min(缓冲, 剩余)——Range 场景文件尾界
                Some(f) => (
                    f.fd,
                    c.read_buf.get() as *mut u8,
                    f.offset,
                    (READ_BUF_CAP as u64).min(f.remaining),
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
        // SAFETY: buf 为 conn.read_buf（Box 堆对象，存活至任务结束）。
        unsafe {
            assert!(self.ring.push(sqe), "file read SQE push 失败");
        }
    }

    // ---- h2 proxy 流任务（独立 slab 流任务承载；scoped 设计偏差记录见
    // docs/user-guide.md §8） ----

    /// Proxy-decision dispatch (called by feed_h2): busy → queue;
    /// otherwise create the stream task. Proxy-decision registration
    /// (mirrors ngx_http_v2's create_stream → upstream binding):
    /// busy/active/queue marks are set immediately; the stream-task
    /// spawn is deferred until after feed_h2's frame handling — the
    /// first feed's SETTINGS must enter lead_frames first (otherwise
    /// stream frames would race ahead on the wire). When Some is
    /// returned, the caller owns spawn_h2_stream.
    fn dispatch_h2_proxy(
        &self,
        conn: &mut HttpConn,
        q: H2Queued,
    ) -> Option<(Arc<Mutex<H2Shared>>, H2Queued)> {
        let shared = conn
            .h2_shared
            .get_or_insert_with(|| Arc::new(Mutex::new(H2Shared::new())))
            .clone();
        {
            let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.client_fd = conn.fd;
            sh.remote_addr = conn.peer.ip().to_string();
            // TLS 共享（对照 ngx_http_v2 的 ssl 会话随 c 传递——
            // 流任务代写时加密响应帧）
            if let Some(t) = conn.tls.as_ref() {
                sh.tls = Some(t.inner.clone());
            }
            if sh.busy {
                // 单活跃流约束（偏差记录）：排队串行
                sh.queue.push_back(q);
                return None;
            }
            sh.busy = true;
            sh.active = q.stream_id;
        }
        Some((shared, q))
    }

    /// Stream-task creation (mirrors ngx_http_v2's create_stream →
    /// upstream init): resolve/socket (failure → a preset error-frame
    /// task) → Connect SQE.
    fn spawn_h2_stream(&mut self, shared: Arc<Mutex<H2Shared>>, q: H2Queued) {
        let H2Queued {
            stream_id,
            req,
            pass,
            upstream_uri,
            timeouts,
            retry,
            body,
            priority: _, // 调度已在 take_next_queued 消费
        } = q;
        // 目标解析（对照 upstream init 的 peer 选择）
        let (target_host, target_port): (String, u16) = match self.config.find_upstream(&pass.host)
        {
            Some(idx) => {
                let i = self.rr_pick(idx);
                let srv = &self.config.upstreams[idx].servers[i];
                (srv.host.clone(), srv.port)
            }
            None => (pass.host.clone(), pass.port),
        };
        // 异步 DNS（对照 ngx_resolver——缓存命中直连；未命中 →
        // DnsJob 挂起 + 心跳轮询续接；偏差记录：延迟 ≤ 心跳周期）
        if target_host.parse::<std::net::IpAddr>().is_err() {
            if let Some((sa, _naddrs)) = self.dns_cache.pick(&target_host) {
                // 地址级失败切换候选（对照 round_robin naddrs 预算——
                // 多地址 = 多对等）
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
                    ProxySession::dummy(),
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
            Err(_) => return, // 上面已判 is_err——不可达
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
        // $proxy_host（命名 upstream → 组名；字面 → host[:port]）
        let host_header = if self.config.find_upstream(&pass_host).is_some() {
            pass_host.clone()
        } else {
            proxy::proxy_host_header(&pass_host, pass_port)
        };
        // upstream keepalive 池（对照 ngx_http_upstream_keepalive_module
        // ——组配置 keepalive 才入池；字面 host 无池）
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
        // 空闲连接复用（对照 keepalive 取池路径）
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
        // socket/addr 失败 → 预置 502 帧任务（DNS 已由调用方解析）
        let (op, out_pending, upstream, dead, dead_status) =
            match to_sockaddr(target).map(|(d, sa, l)| (target, d, sa, l)) {
                Ok((_t, domain, sa, sa_len)) => {
                    // 复用池连接：跳过 socket/connect（对照 upstream
                    // init 复用分支——直接 Sending）
                    if let Some(fd) = idle {
                        let method = req.line.method;
                        return self.spawn_h2_stream_ready(
                            shared,
                            stream_id,
                            req,
                            Box::new(ProxySession {
                                sockaddr: sa,
                                sa_len,
                                fd,
                                phase: ProxyPhase::Sending,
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
                                timeout_ts: UnsafeCell::new(unsafe { mem::zeroed() }),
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
                            }),
                            false,
                            0,
                            H2Op::UpstreamWrite,
                            Vec::new(),
                            candidates,
                            retry,
                        );
                    }
                    // make_upstream_socket：socket/fcntl 失败统一 -1
                    // （内部已关 fd）——阻塞 fd 不入 io_uring 路径
                    let fd = make_upstream_socket(domain);
                    if fd < 0 {
                        ngx_core::ngx_warn!("h2 proxy socket failed");
                        (
                            H2Op::ClientWrite,
                            Self::h2_error_frames(stream_id, 502),
                            ProxySession::dummy(),
                            true,
                            502u16,
                        )
                    } else {
                        (
                            H2Op::Connect,
                            Vec::new(),
                            Box::new(ProxySession {
                                sockaddr: sa,
                                sa_len,
                                fd,
                                phase: ProxyPhase::Connecting,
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
                                timeout_ts: UnsafeCell::new(unsafe { mem::zeroed() }),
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
                            }),
                            false,
                            0,
                        )
                    }
                }
                Err(_) => (
                    H2Op::ClientWrite,
                    Self::h2_error_frames(stream_id, 502),
                    ProxySession::dummy(),
                    true,
                    502,
                ),
            };
        self.spawn_h2_stream_ready(
            shared,
            stream_id,
            req,
            upstream,
            dead,
            dead_status,
            op,
            out_pending,
            candidates,
            retry,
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
        upstream: Box<ProxySession>,
        dead: bool,
        dead_status: u16,
        op: H2Op,
        out_pending: Vec<u8>,
        dns_candidates: Vec<SocketAddr>,
        retry: config::NextUpstreamPolicy,
    ) {
        let mut task = H2ProxyStream {
            shared,
            stream_id,
            req,
            upstream,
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
            read_buf: Box::new(UnsafeCell::new([0u8; READ_BUF_CAP])),
            registry: self.registry.clone(),
            config: self.config.clone(),
        };
        // 错误预置路径：lead_frames（首 feed SETTINGS）先行——
        // 对照 h2_begin_client_write 同型消化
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
        use crate::h2::frame::{flags, write_frame, FrameType};
        let resp = error_page(HttpVersion { major: 2, minor: 0 }, status, false);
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
        let block = crate::h2::hpack::encode(status, &hdr_refs);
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
    fn h2_fail(&mut self, t: &mut H2ProxyStream, status: u16) {
        use crate::h2::frame::{write_frame, FrameType};
        if t.hdr_sent {
            let mut p = Vec::with_capacity(4);
            p.extend_from_slice(&0x2u32.to_be_bytes()); // INTERNAL_ERROR
            write_frame(FrameType::RstStream, 0, t.stream_id, &p, &mut t.out_pending);
            t.dead = true;
            t.dead_status = t.final_status;
        } else {
            t.out_pending = Self::h2_error_frames(t.stream_id, status);
            t.dead = true;
            t.dead_status = status;
        }
        t.op = H2Op::ClientWrite;
        t.write_off = 0;
    }

    /// HEADERS frame construction + framing-mode init (once, after
    /// hdr_done).
    fn h2_init_framing(&mut self, t: &mut H2ProxyStream) {
        use crate::h2::frame::{flags, write_frame, FrameType};
        let sl = t.upstream.status.as_ref().expect("状态行已解析");
        t.final_status = sl.status;
        t.final_headers = proxy::filter_response_headers(&t.upstream.headers);
        // h2 线路规则：连接特定头剔除（对照 response_frames 过滤）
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
        let block = crate::h2::hpack::encode(sl.status, &hdr_refs);
        let framing = match t.upstream.body_expect {
            Some(BodyFraming::Length(n)) if n > 0 => Some(StreamFraming::Length { total: n }),
            Some(BodyFraming::Chunked) => Some(StreamFraming::Chunked(ChunkDecoder::new())),
            Some(BodyFraming::UntilClose) => Some(StreamFraming::UntilClose),
            _ => None, // None / Length(0)：无 body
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
            t.upstream.stream = Some(ProxyStreamState {
                framing: f,
                sent: 0,
                finishing: false,
                version: sl.version,
                status: sl.status,
                headers: t.final_headers.clone(),
                keep_alive: false,
            });
        }
    }

    /// DATA frame append (≤16384 chunking — deviation note: the
    /// send window is not enforced; END_STREAM rides the last
    /// chunk; a separately arriving termination is carried by a
    /// zero-length DATA).
    fn h2_append_data_frames(&mut self, t: &mut H2ProxyStream, out: &[u8]) {
        use crate::h2::frame::{flags, write_frame, FrameType};
        const MAXF: usize = 16384;
        let (finishing, length_done) = match t.upstream.stream.as_ref() {
            Some(st) => (
                st.finishing,
                st.framing
                    .length()
                    .map(|tot| st.sent >= tot)
                    .unwrap_or(false),
            ),
            None => (false, false),
        };
        let done = finishing || length_done;
        let mut off = 0;
        while off < out.len() {
            let n = MAXF.min(out.len() - off);
            let last = done && off + n >= out.len();
            write_frame(
                FrameType::Data,
                if last && !t.end_stream_sent {
                    flags::END_STREAM
                } else {
                    0
                },
                t.stream_id,
                &out[off..off + n],
                &mut t.out_pending,
            );
            if last {
                t.end_stream_sent = true;
            }
            off += n;
        }
        if done && !t.end_stream_sent && out.is_empty() {
            // 终止单独到达（无新数据）：零长 DATA END_STREAM
            write_frame(
                FrameType::Data,
                flags::END_STREAM,
                t.stream_id,
                b"",
                &mut t.out_pending,
            );
            t.end_stream_sent = true;
        }
    }

    /// Stream finalization: LOG phase (synthesized resp —
    /// sent_bytes semantics) → release busy → the queue continues
    /// with the next stream.
    fn h2_stream_complete(&mut self, t: H2ProxyStream) {
        let status = if t.dead {
            t.dead_status
        } else {
            t.final_status
        };
        let sent = t.upstream.stream.as_ref().map(|s| s.sent).unwrap_or(0);
        let (shared, remote, next) = {
            let mut sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.busy = false;
            sh.active = 0;
            (
                t.shared.clone(),
                sh.remote_addr.clone(),
                // Priority scheduling selection (simplified scoped version of the ngx_http_v2
                // priority tree — dependency satisfaction + higher weight first)
                sh.take_next_queued(),
            )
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
        // 上游 fd 入池（对照 keepalive 模块入池条件——帧完整（非
        // UntilClose）+ 上游未 close + 队列未满；fd 移交池后
        // sess.fd = -1，Drop 不关）
        let mut t = t;
        if let Some((host, port, cap)) = t.upstream.pool_key.clone() {
            let framing_ok = t.upstream.body_expect != Some(BodyFraming::UntilClose);
            let upstream_close = t.upstream.headers.iter().any(|h| {
                h.name == b"connection"
                    && String::from_utf8_lossy(&h.value)
                        .to_lowercase()
                        .contains("close")
            });
            if t.upstream.fd >= 0
                && framing_ok
                && !upstream_close
                && self.pool_has_room(cap, &host, port)
            {
                self.upstream_pool
                    .entry((host, port))
                    .or_default()
                    .push(t.upstream.fd);
                t.upstream.fd = -1;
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
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut t = match Arc::try_unwrap(task) {
            Ok(Task::H2Stream(b)) => *b,
            Ok(_) | Err(_) => return,
        };
        // 中止检查（RST_STREAM / 连接关闭）：不再写 client fd
        if t.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .abort
            .load(Ordering::Relaxed)
        {
            return; // drop：上游 fd 关闭
        }
        match t.op {
            H2Op::Connect => {
                if res == 0 {
                    t.upstream.phase = ProxyPhase::Sending;
                    t.op = H2Op::UpstreamWrite;
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_h2_upstream_write(nc);
                } else if res != -libc::ETIME
                    && Self::h2_failover_error_allowed(&t.retry)
                    && !t.dns_candidates.is_empty()
                {
                    // 地址级失败切换（对照 round_robin naddrs 对等预算
                    // ——多地址 = 多对等；connect 失败 → 下一地址重试，
                    // 候选尽才 502）。策略门禁对照 ngx_http_upstream_next
                    // 的 next_upstream 类检查：`error` 类关闭（off）时
                    // 不做地址切换。偏差记录：tries/timeout 预算未在
                    // DNS 地址列表路径强制（留后续）
                    let next = t.dns_candidates.remove(0);
                    // close_fd：关闭并复位 -1——后续 socket() 失败时
                    // Drop 不会对已释放编号二次 close（review P2）
                    t.upstream.close_fd();
                    let mut reconnected = false;
                    if let Ok((domain, sa, sa_len)) = to_sockaddr(next) {
                        // make_upstream_socket：fcntl 失败即弃（关 fd
                        // 返 -1）——不让阻塞 fd 进入 io_uring 路径
                        let fd = make_upstream_socket(domain);
                        if fd >= 0 {
                            t.upstream.sockaddr = sa;
                            t.upstream.sa_len = sa_len;
                            t.upstream.fd = fd;
                            t.upstream.phase = ProxyPhase::Connecting;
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
                    t.upstream.req_off += res as usize;
                    if t.upstream.req_off >= t.upstream.req_buf.len() {
                        t.op = H2Op::UpstreamRead;
                        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                        self.register_h2_upstream_read(nc);
                    } else {
                        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                        self.register_h2_upstream_write(nc);
                    }
                } else {
                    let st = if res == -libc::ETIME { 504 } else { 502 };
                    self.h2_fail(&mut t, st);
                    self.h2_begin_client_write(t);
                }
            }
            H2Op::UpstreamRead => {
                if res > 0 {
                    let n = res as usize;
                    // SAFETY: Read 已完成，内核不再写 read_buf
                    let data: &[u8] =
                        unsafe { std::slice::from_raw_parts(t.read_buf.get() as *const u8, n) };
                    t.upstream.resp_buf.extend_from_slice(data);
                    // 增量解析（状态行 + 头块——复用 HTTP/1 路径）
                    match Self::proxy_parse(&mut t.upstream, false) {
                        // 响应齐达（单读快路径——小响应）：HEADERS +
                        // DATA(END_STREAM) 一次交付（对照 proxy_parse
                        // Complete 语义：status 已被 take）
                        ProxyParseOutcome::Complete(pc) if !t.hdr_sent => {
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
                                let n = 16384.min(pc.body.len() - off);
                                let last = off + n >= pc.body.len();
                                write_frame(
                                    FrameType::Data,
                                    if last { flags::END_STREAM } else { 0 },
                                    t.stream_id,
                                    &pc.body[off..off + n],
                                    &mut t.out_pending,
                                );
                                off += n;
                            }
                            t.end_stream_sent = true;
                            self.h2_begin_client_write(t);
                            return;
                        }
                        ProxyParseOutcome::BadGateway => {
                            self.h2_fail(&mut t, 502);
                            self.h2_begin_client_write(t);
                            return;
                        }
                        _ => {}
                    }
                    if t.upstream.hdr_done && t.upstream.stream.is_none() {
                        self.h2_init_framing(&mut t);
                        if t.upstream.stream.is_none() {
                            // 无 body：HEADERS(END_STREAM) 写毕定稿
                            self.h2_begin_client_write(t);
                            return;
                        }
                    }
                    if t.upstream.stream.is_some() {
                        let mut out: Vec<u8> = Vec::new();
                        if Self::stream_advance(&mut t.upstream, &mut out).is_err() {
                            // 上游 chunked 畸形：头已发 → RST
                            self.h2_fail(&mut t, 502);
                            self.h2_begin_client_write(t);
                            return;
                        }
                        self.h2_append_data_frames(&mut t, &out);
                        self.h2_begin_client_write(t);
                        return;
                    }
                    // 头未完成 → 续读
                    let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
                    self.register_h2_upstream_read(nc);
                } else if res == 0 {
                    // EOF：UntilClose → 收尾（零长 DATA END_STREAM）；
                    // 其余 → 上游提前关闭
                    let uc = t
                        .upstream
                        .stream
                        .as_ref()
                        .map(|s| matches!(s.framing, StreamFraming::UntilClose))
                        .unwrap_or(false);
                    if uc {
                        if let Some(st) = t.upstream.stream.as_mut() {
                            st.finishing = true;
                        }
                        self.h2_append_data_frames(&mut t, b"");
                        self.h2_begin_client_write(t);
                    } else {
                        ngx_core::ngx_warn!("h2 proxy upstream premature close");
                        self.h2_fail(&mut t, 502);
                        self.h2_begin_client_write(t);
                    }
                } else {
                    let st = if res == -libc::ETIME { 504 } else { 502 };
                    self.h2_fail(&mut t, st);
                    self.h2_begin_client_write(t);
                }
            }
            H2Op::ClientWrite => {
                if res < 0 {
                    // client 写失败（连接关闭等）：放弃（abort 路径）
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
                // 单写者代刷：conn 任务延迟帧先行（对照帧完整性）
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
                // 定稿判定
                let finish = match t.upstream.stream.as_ref() {
                    None => true, // 无 body 响应：HEADERS(END_STREAM) 后定稿
                    Some(st) => {
                        st.finishing
                            || st
                                .framing
                                .length()
                                .map(|tot| st.sent >= tot)
                                .unwrap_or(false)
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

    // ---- h2 流任务 SQE 注册（对照 register_proxy_* 同型；
    // sockaddr/read_buf/timeout_ts 均 Box 堆稳定地址） ----

    fn register_h2_connect(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len, timeout) = match &*task {
            Task::H2Stream(b) => (
                b.upstream.fd,
                &b.upstream.sockaddr as *const sockaddr_storage as *const sockaddr,
                b.upstream.sa_len,
                b.upstream.timeouts.connect,
            ),
            _ => return,
        };
        drop(task);
        let sqe = opcode::Connect::new(Fd(fd), ptr, len)
            .build()
            .user_data(cookie);
        // SAFETY: sockaddr 位于 Box<ProxySession> 堆（地址稳定）。
        unsafe {
            self.ring.push(sqe);
        };
        self.push_h2_timeout(cookie, timeout);
    }

    fn register_h2_upstream_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len, timeout) = match &*task {
            Task::H2Stream(b) => {
                let buf = &b.upstream.req_buf[b.upstream.req_off..];
                (
                    b.upstream.fd,
                    buf.as_ptr(),
                    buf.len(),
                    b.upstream.timeouts.send,
                )
            }
            _ => return,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: req_buf 位于 Box<ProxySession> 堆（地址稳定）。
        unsafe {
            self.ring.push(sqe);
        };
        self.push_h2_timeout(cookie, timeout);
    }

    fn register_h2_upstream_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf, timeout) = match &*task {
            Task::H2Stream(b) => (
                b.upstream.fd,
                b.read_buf.get() as *mut u8,
                b.upstream.timeouts.read,
            ),
            _ => return,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: read_buf 位于任务 Box 堆（地址稳定至任务结束）。
        unsafe {
            self.ring.push(sqe);
        };
        self.push_h2_timeout(cookie, timeout);
    }

    fn register_h2_client_write(&mut self, cookie: Cookie) {
        // TLS 单写者加密（对照 ngx_ssl_write）：out_pending 明文帧 →
        // rustls 记录替换（write_off==0 纪律——部分写重提交路径已是
        // 密文，跳过）。共享 rustls 与 conn 读路径并发（busy 单写者）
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
            let task = match self.slab.remove(cookie) {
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
                    return; // 放弃：abort/关闭路径（conn drop 关 fd）
                }
                t.out_pending = enc;
            }
            self.slab.insert(Task::H2Stream(Box::new(t)))
        } else {
            cookie
        };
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
        // SAFETY: out_pending 位于任务 Box 堆；client fd 借用 conn
        // （中止信号拦截复用窗口——偏差记录同既有写路径风险面）。
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// Client-write registration (digests lead_frames first: the
    /// first feed's SETTINGS frame must go on the wire before stream
    /// frames — RFC 7540 §6.5; mirrors ngx_http_v2's init order).
    fn h2_begin_client_write(&mut self, mut t: H2ProxyStream) {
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

    /// h2 stream-task Timeout SQE arm (same shape as
    /// push_proxy_timeout; the timespec lives on the Box<ProxySession>
    /// heap — stable address).
    fn push_h2_timeout(&mut self, cookie: Cookie, d: Duration) {
        let ts = match self.slab.get(cookie) {
            Some(t) => match &*t {
                Task::H2Stream(b) => Some(b.upstream.timeout_ts.get()),
                _ => None,
            },
            None => None,
        };
        let ts = match ts {
            Some(p) => p,
            None => return,
        };
        // SAFETY: 重臂写入与旧 SQE 内核读取的竞态后果无害（世代
        // 失效拦截旧 CQE——对照 push_proxy_timeout 注释）。
        unsafe {
            *ts = timespec(d);
            self.ring.push(one_shot(&*ts, cookie));
        };
    } // ---- proxy 状态机（对照 ngx_http_upstream.c 相位子集） ----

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
        let req = conn
            .pending_request
            .as_ref()
            .expect("proxy 需暂存请求")
            .clone();
        let body = if conn.proxy_body_store {
            mem::take(&mut conn.body_buf)
        } else {
            Vec::new()
        };
        // 目标解析：命名 upstream → 加权轮询选择组内服务器（对照
        // ngx_http_upstream_get_round_robin_peer）；字面 host → DNS
        // resolve（偏差：阻塞、取首地址，异步 c-ares 留后续）。
        let mut chosen_idx: Option<usize> = None;
        let mut hash_key: Option<Vec<u8>> = None;
        let (target_host, target_port): (String, u16) = match self.config.find_upstream(&pp.host) {
            Some(idx) => {
                // 算法分派选取（对照各 *_module 方法指令；健康过滤
                // 共用——全不可用 → 502 "no live upstreams"）
                let alg = self.config.upstreams[idx].algorithm.clone();
                if let config::UpstreamAlgorithm::Hash { key } = &alg {
                    hash_key = self.hash_key_bytes(key, &req, conn.peer.ip());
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
        // upstream keepalive：组配置 keepalive → 池键 + 容量
        // （对照 ngx_http_upstream_keepalive_module；字面 host 无池）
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
        // 对等重试元数据（对照 ngx_http_upstream_test_next 2571 行）：
        // 组 = 服务器数预算（peer.tries）；字面 host = 1（无重试）；
        // attempts 初值 1 = 首次对等选择已消耗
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
        // 空闲连接复用（对照 keepalive 模块取池路径；陈旧死连接
        // 失败 → proxy_next_retry 静默重连）
        let idle = match &pool_key {
            Some((h, p, _)) => self.pop_idle_conn(h, *p),
            None => None,
        };
        // $proxy_host（对照 ngx_http_proxy_set_vars：URL host 原样——
        // 命名 upstream 时即组名，对照 ngx_http_proxy_eval 1141 行
        // set_vars(&url)）+ 请求构造
        let host = if self.config.find_upstream(&pp.host).is_some() {
            // 命名 upstream：Host = 组名（无端口后缀——URL 无端口时
            // no_port 语义）
            pp.host.clone()
        } else {
            proxy::proxy_host_header(&pp.host, pp.port)
        };
        let req_buf = proxy::build_proxy_request(
            req.line.method,
            &upstream_uri,
            req.line.args.as_deref(),
            &req.headers,
            &host,
            &body,
            keepalive,
        );
        // 复用路径：跳过 connect（对照 upstream init 的复用分支）
        if let Some(fd) = idle {
            conn.proxy = Some(Box::new(ProxySession {
                sockaddr: unsafe { mem::zeroed() },
                sa_len: 0,
                fd,
                phase: ProxyPhase::Sending,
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
                pool_key,
                timeouts,
                timeout_ts: UnsafeCell::new(unsafe { mem::zeroed() }),
                stream: None,
                meta,
                reused: true,
            }));
            conn.state = ConnState::ProxySending;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_proxy_write(nc);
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
                // DNS 缓存命中（对照 ngx_resolver 缓存路径）：轮询取
                // 地址直连；地址数扩展 peer_tries 预算（对照
                // round_robin 519 行 naddrs——多地址 = 多对等，
                // connect 失败 → 重试轮至下一地址）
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
                // 挂起等待（对照 ngx_resolver 的 waiting 队列）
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
            // h2 流任务等待者（对照 ngx_resolve_name_done 回调路径）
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
                                    ProxySession::dummy(),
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
                            ProxySession::dummy(),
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
                None => continue, // 连接已不存在（防御：QUIT 清空等）
            };
            match res.result {
                Ok((addrs, ttl)) => {
                    let DnsWait {
                        req_buf,
                        pool_key,
                        timeouts,
                        mut meta,
                    } = wait;
                    // 入缓存（对照 ngx_resolver 缓存写入——TTL =
                    // `valid=` 覆盖或响应记录 TTL）+ 轮询选取
                    // （地址数扩展 peer_tries——多地址 = 多对等预算）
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
        // make_upstream_socket：socket/fcntl 失败统一 -1（内部已关
        // fd）——阻塞 fd 不入 io_uring 路径（对照 ngx_nonblocking）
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
        // TCP_NODELAY 已由 make_upstream_socket 设置（对照 nginx
        // tcp_nodelay 默认 on——上游连接）
        conn.proxy = Some(Box::new(ProxySession {
            sockaddr: sa,
            sa_len,
            fd,
            phase: ProxyPhase::Connecting,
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
            timeout_ts: UnsafeCell::new(unsafe { mem::zeroed() }),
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
    ///   peer budget + reused; mirrors test_next's line-2596
    ///   tries > 1 check)
    /// → total-time budget (proxy_next_upstream_timeout; 0 =
    ///   unlimited)
    /// → non-idempotent methods (POST/LOCK/PATCH) are not retried
    ///   after the full request send unless the non_idempotent flag
    ///   is set (mirrors FT_NON_IDEMPOTENT)
    fn proxy_can_retry(sess: &ProxySession, class: u32) -> bool {
        sess.status.is_none()
            && sess.meta.retry.flags & class != 0
            && Self::proxy_retry_budget_ok(sess)
    }

    /// Retry budget check (class-agnostic — shared by status-class
    /// retries): budget + total time + non-idempotent gate.
    fn proxy_retry_budget_ok(sess: &ProxySession) -> bool {
        let sent = sess.req_off >= sess.req_buf.len();
        let non_idem = sent
            && matches!(sess.method, Method::Post | Method::Lock | Method::Patch)
            && sess.meta.retry.flags & config::FT_NON_IDEMPOTENT == 0;
        if non_idem {
            return false;
        }
        let m = &sess.meta;
        // 预算：tries 指令优先（0 = 无限 → peer 预算）；对照
        // ngx_http_upstream_next 4413 行复用 cached → tries++
        let budget = if m.retry.tries > 0 {
            m.retry.tries as usize
        } else {
            m.peer_tries + usize::from(sess.reused)
        };
        if m.attempts >= budget as u32 {
            return false;
        }
        // 总时长预算（proxy_next_upstream_timeout；0 = 无限）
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
            _ => return false,
        };
        sess.meta.retry.flags & bit != 0 && Self::proxy_retry_budget_ok(sess)
    }

    /// Failure health counting (mirrors
    /// ngx_http_upstream_free_round_robin_peer: FT_ERROR/TIMEOUT/
    /// INVALID_HEADER → peer->fails++ + checked = now; the exclusion
    /// condition is fails >= max_fails && now - checked <=
    /// fail_timeout (get_peer)). **Single-server groups never count
    /// failures** (mirrors the single branch's constant fails reset
    /// — stale-keepalive retries are unaffected by health marking).
    /// http_xxx status classes do not count failures (the server is
    /// alive).
    fn proxy_mark_failure(&mut self, sess: &ProxySession) {
        if let (Some(ui), Some(si)) = (sess.meta.upstream_idx, sess.meta.server_idx) {
            if self.config.upstreams[ui].servers.len() <= 1 {
                return; // single：对照 free 的 fails 复位分支
            }
            let h = &mut self.peer_health[ui][si];
            h.fails += 1;
            // 窗口自最近失败滑动（对照 checked = now）
            h.down_since = Some(std::time::Instant::now());
        }
    }

    /// Health reset on success/non-failure outcomes (mirrors
    /// free_round_robin_peer's else branch: fails = 0 + available
    /// restored).
    fn proxy_mark_success(&mut self, sess: &ProxySession) {
        if let (Some(ui), Some(si)) = (sess.meta.upstream_idx, sess.meta.server_idx) {
            let h = &mut self.peer_health[ui][si];
            h.fails = 0;
            h.down_since = None;
        }
    }

    /// Execute a retry (after the proxy_can_retry predicate):
    /// consume sess (Drop closes the dead fd — mirrors
    /// ngx_close_connection), pick the next peer (round-robin
    /// advance within the group / a fresh connection to the same
    /// host for literal hosts) and redispatch.
    fn proxy_retry_next(&mut self, conn: HttpConn, sess: Box<ProxySession>) {
        let meta0 = sess.meta.clone();
        let peer_tries = meta0.peer_tries + usize::from(sess.reused);
        let attempts = meta0.attempts + 1;
        // 下一对等：组内再轮询（对照 round_robin peer.get 推进）；
        // 字面 host → 同主机重连（新连接；字面无池——pool_key 恒
        // None）
        let mut chosen: Option<usize> = None;
        let (target, pool_key) = match meta0.upstream_idx {
            Some(idx) => {
                // 健康过滤轮询（对照 round_robin down/max_fails 剔除；
                // 全不可用 → 502 "no live upstreams"）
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
        let req_buf = sess.req_buf.clone(); // 请求复用（Host = 组名/字面不变）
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
            // 总时长预算基准：首次可重试失败时刻（对照
            // proxy_next_upstream_timeout 的 ngx_current_msec 起点）
            retry_start: meta0
                .retry_start
                .or_else(|| Some(std::time::Instant::now())),
        };
        drop(sess); // 关死 fd（对照 ngx_close_connection）
        ngx_core::ngx_warn!("upstream retry: attempt {}", attempts);
        self.proxy_begin(conn, req_buf, pool_key, timeouts, meta);
    }

    /// Connect CQE (mirrors the ngx_event_connect_peer callback).
    fn on_proxy_connect(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.proxy.take().expect("proxy 会话");
        if res == 0 {
            // 连接建立 → 发送上游请求（对照 ngx_http_upstream_send_request）
            sess.phase = ProxyPhase::Sending;
            sess.req_off = 0;
            conn.proxy = Some(sess);
            conn.state = ConnState::ProxySending;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_proxy_write(nc);
        } else if res == -libc::ETIME {
            // 连接超时（对照 proxy_connect_timeout → FT_TIMEOUT
            // 可重试；预算耗尽 → 504）
            ngx_core::ngx_warn!("proxy connect timeout");
            if Self::proxy_can_retry(&sess, config::FT_TIMEOUT) {
                self.proxy_mark_failure(&sess);
                self.proxy_retry_next(conn, sess);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, 504);
        } else {
            // 连接失败（对照 FT_ERROR 可重试；预算耗尽 → 502）
            ngx_core::ngx_warn!("proxy connect failed: {}", res);
            if Self::proxy_can_retry(&sess, config::FT_ERROR) {
                self.proxy_mark_failure(&sess);
                self.proxy_retry_next(conn, sess);
                return;
            }
            drop(sess); // 关上游 fd（对照 ngx_close_connection）
            self.proxy_upstream_failed(conn, 502);
        }
    }

    /// Upstream-write CQE (partial-write remainder resubmission,
    /// mirrors the ngx_writev_chain loop).
    fn on_proxy_write(&mut self, res: i32, cookie: Cookie) {
        let task = match self.slab.remove(cookie) {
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
        } else if res == -libc::ETIME {
            // 写超时（对照 proxy_send_timeout → FT_TIMEOUT 可重试；
            // 预算耗尽 → 504）
            ngx_core::ngx_warn!("proxy send timeout");
            if Self::proxy_can_retry(&sess, config::FT_TIMEOUT) {
                self.proxy_mark_failure(&sess);
                self.proxy_retry_next(conn, sess);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, 504);
        } else {
            // 写错误（对照 FT_ERROR——含复用死连接的 RST/EPIPE；
            // 预算耗尽 → 502）
            ngx_core::ngx_warn!("proxy write error: {}", res);
            if Self::proxy_can_retry(&sess, config::FT_ERROR) {
                self.proxy_mark_failure(&sess);
                self.proxy_retry_next(conn, sess);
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
                // 解码器内部缓存不完整块——可用区整体消费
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
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.proxy.take().expect("proxy 会话");
        // 流式转发期（对照 ngx_http_upstream copy）：不再走解析管线
        if sess.stream.is_some() {
            if res > 0 {
                let n = res as usize;
                // SAFETY: Read 已完成，内核不再写 read_buf；n <= READ_BUF_CAP
                let data: &[u8] =
                    unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
                sess.resp_buf.extend_from_slice(data);
                let mut out: Vec<u8> = Vec::new();
                let advancing = Self::stream_advance(&mut sess, &mut out);
                match advancing {
                    Err(_) => {
                        // 上游 chunked 畸形：头已发无法改写状态码 → 关连接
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
                // 防御：无可转字节且未收尾（不应达——写完成才注册读）→ 续读
                conn.proxy = Some(sess);
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_proxy_read(nc);
                return;
            }
            // res == 0：UntilClose → 正常终止（终止块入写缓冲）；
            // 其余（Length 未达/clunked 未终止）→ 上游提前关闭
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
            // res < 0：IO/超时错误。头已发出无法改写状态码 → 关连接
            // （对照 ngx_http_upstream prematurely closed）
            ngx_core::ngx_warn!("proxy upstream interrupted during stream (res={})", res);
            drop(sess);
            return; // conn drop：关客户端/上游 fd
        }
        if res > 0 {
            let n = res as usize;
            // SAFETY: Read 已完成，内核不再写 read_buf；n <= READ_BUF_CAP
            let data: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
            sess.resp_buf.extend_from_slice(data);
        } else if res < 0 {
            // 读超时 → FT_TIMEOUT（对照 proxy_read_timeout）；其余 IO
            // 错误 → FT_ERROR——均可重试（预算耗尽 → 504/502）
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
            if Self::proxy_can_retry(&sess, class) {
                self.proxy_mark_failure(&sess);
                self.proxy_retry_next(conn, sess);
                return;
            }
            drop(sess);
            self.proxy_upstream_failed(conn, if timeout { 504 } else { 502 });
            return;
        }
        // eof（res==0）且响应头未达 → 上游提前关闭（对照
        // process_header "upstream prematurely closed connection" →
        // FT_ERROR；复用死连接的典型陈旧竞态——可重试则静默重连）
        if res == 0 && sess.status.is_none() && Self::proxy_can_retry(&sess, config::FT_ERROR) {
            self.proxy_mark_failure(&sess);
            self.proxy_retry_next(conn, sess);
            return;
        }
        // eof（res==0）或新数据 → 推进解析
        match Self::proxy_parse(&mut sess, res == 0) {
            ProxyParseOutcome::NeedMore => {
                // 流式快速路径（对照 ngx_http_upstream copy 送达）：
                // length/chunked/UntilClose + 非 0.9 → body 分块直送
                // 客户端——**全状态码**（对照 nginx copy 循环不看状态
                // 码；≥300 同样流式，proxy_intercept_errors 缺省 off
                // 语义——上游错误体透传）。缓冲转发保留为回退：
                // None（204/304/1xx 无体）/0.9/单块齐达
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
                        .unwrap_or(false);
                if eligible {
                    // 流式送达开始 = 上游健康（对照 free_round_robin
                    // 成功分支 fails 复位）
                    self.proxy_mark_success(&sess);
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
                        // 客户端 chunked（对照 ngx_http_chunked_filter；
                        // 上游 TE 头已被过滤保留时不重复）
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
                    // 首批转发（已收字节中的 body 区）
                    let mut out: Vec<u8> = Vec::new();
                    if Self::stream_advance(&mut sess, &mut out).is_err() {
                        ngx_core::ngx_warn!("proxy upstream chunked malformed");
                        drop(sess);
                        return;
                    }
                    sess.resp_buf.clear();
                    sess.hdr_end = 0; // 流式期 body 区从偏移 0 起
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
                // 状态码类重试（对照 ngx_http_upstream_next 的
                // FT_HTTP_xxx 路径：响应未送客户端 → 换对等重试；
                // http_xxx 不计失败——健康复位对照 free_round_robin
                // 的 else 分支）
                if let Some(st) = sess.status.as_ref() {
                    if Self::proxy_status_retry_ok(&sess, st.status) {
                        self.proxy_mark_success(&sess);
                        self.proxy_retry_next(conn, sess);
                        return;
                    }
                }
                // 响应完整送达 = 上游健康（对照 free_round_robin
                // 成功分支 fails 复位）
                self.proxy_mark_success(&sess);
                // upstream keepalive 入池（对照 keepalive 模块：可池
                // 条件 = 帧完整（非 UntilClose）+ 上游未 close +
                // 队列未满）；fd 移交池后 sess.fd = -1（Drop 不关）
                if let Some((host, port, cap)) = sess.pool_key.clone() {
                    let framing_ok = sess.body_expect != Some(BodyFraming::UntilClose);
                    let upstream_close = sess.headers.iter().any(|h| {
                        h.name == b"connection"
                            && String::from_utf8_lossy(&h.value)
                                .to_lowercase()
                                .contains("close")
                    });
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
                // 响应头畸形（对照 FT_INVALID_HEADER——缺省不在
                // error|timeout 集，仅标志开启时重试）
                if Self::proxy_can_retry(&sess, config::FT_INVALID_HEADER) {
                    self.proxy_mark_failure(&sess);
                    self.proxy_retry_next(conn, sess);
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
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        if res < 0 {
            ngx_core::ngx_warn!("proxy stream client write error: {}", res);
            return; // conn/sess drop：关 fd
        }
        let mut sess = conn.proxy.take().expect("proxy 会话");
        conn.write_off += res as usize;
        if conn.write_off < conn.write_buf.len() {
            // 部分写：余量重提交（对照 ngx_writev_chain 循环）
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_write(nc);
            return;
        }
        conn.write_buf.clear();
        conn.write_off = 0;
        // 完成判定：finishing（chunked 终止块/UntilClose EOF 已排入
        // 写缓冲）或 Length 发尽
        let finish = {
            let st = sess.stream.as_ref().expect("流态");
            st.finishing || st.framing.length().map(|t| st.sent >= t).unwrap_or(false)
        };
        if !finish {
            // 续读上游（超时重臂在 register_proxy_read）
            conn.state = ConnState::ProxyReceiving;
            conn.proxy = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_proxy_read(nc);
            return;
        }
        // 发尽：上游 fd 入池（对照 keepalive 模块入池条件——Length
        // framing 恒非 UntilClose；上游 close 头不入池）
        if let Some((host, port, cap)) = sess.pool_key.clone() {
            let upstream_close = sess.headers.iter().any(|h| {
                h.name == b"connection"
                    && String::from_utf8_lossy(&h.value)
                        .to_lowercase()
                        .contains("close")
            });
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
        // 客户端定稿：LOG 阶段（对照 finalize 记录；r->sent 语义经
        // sent_bytes 提示）+ keepalive/关闭
        let log_line = match conn.pending_request.as_ref() {
            Some(r) => {
                let mut lr = HttpResponse::new(st.version, st.status);
                lr.headers = st.headers.clone();
                lr.keep_alive = st.keep_alive;
                lr.sent_bytes = Some(st.sent);
                self.run_log_phase(&conn, r, &lr)
            }
            None => None,
        };
        conn.keep_alive = st.keep_alive;
        conn.log_line = log_line;
        self.finish_response(conn);
    }

    /// Incremental upstream-response parsing (mirrors
    /// process_status_line + ngx_http_parse_header_line + the
    /// upstream body framing handling).
    fn proxy_parse(sess: &mut ProxySession, eof: bool) -> ProxyParseOutcome {
        // 1. 状态行（对照 ngx_http_parse_status_line）
        if sess.status.is_none() {
            // 流式增量校验：新到字节逐字节过状态机——非法即时 502
            //（无须等待完整 LF；对照 process_status_line 的逐字节语义）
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
                // 首行完整但非法 → 502（对照 upstream 协议错误）
                Err(_) => return ProxyParseOutcome::BadGateway,
            };
            sess.status = Some(sl);
            sess.status_consumed = consumed;
        }
        // 2. 头块（对照 ngx_http_process_header 循环）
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
                    // 理论不达：块以空行结束 → done；防御 NeedMore
                    return ProxyParseOutcome::NeedMore;
                }
            }
        }
        // 3. body 帧判定（对照 upstream 的 length/chunked/close 决策）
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
        // 完成：产物组装（对照 hide_headers 过滤 + chunked 解码）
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
    fn finish_proxy(&mut self, conn: HttpConn, pc: ProxyComplete) {
        let req = conn.pending_request.as_ref();
        let body_only = req.map(|r| r.line.version.is_09()).unwrap_or(false);
        let mut resp = HttpResponse::new(pc.version, pc.status);
        resp.headers = pc.headers;
        resp.body = pc.body;
        // keepalive：客户端连接决策（对照 r->keepalive；上游恒
        // close，不影响客户端相位）
        resp.keep_alive = req.map(decide_keep_alive).unwrap_or(false);
        // error_page 后处理（对照 ngx_http_special_response；请求头
        // 已解析 → 选定 server 的继承链）
        if !self.config.error_pages.is_empty() {
            let host = req
                .and_then(|r| r.header("host"))
                .map(|v| String::from_utf8_lossy(v).into_owned());
            let default_idx = self.default_idx_for(&conn);
            let server = self.config.find_server_for(host.as_deref(), default_idx);
            let orig = req.map(|r| String::from_utf8_lossy(&r.line.uri).into_owned());
            resp = self.apply_error_page(
                &self.config.error_pages,
                resp,
                pc.version,
                server,
                orig.as_deref(),
            );
        }
        // LOG 阶段（对照 NGX_HTTP_LOG_PHASE；模块未配置 → None）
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
    /// dropped by the caller.
    fn proxy_upstream_failed(&mut self, conn: HttpConn, status: u16) {
        let req = conn.pending_request.as_ref();
        let version = req.map(|r| r.line.version).unwrap_or(HttpVersion::HTTP_1_1);
        let ka = req.map(decide_keep_alive).unwrap_or(false);
        let mut resp = error_page(version, status, ka);
        if !self.config.error_pages.is_empty() {
            let host = req
                .and_then(|r| r.header("host"))
                .map(|v| String::from_utf8_lossy(v).into_owned());
            let default_idx = self.default_idx_for(&conn);
            let server = self.config.find_server_for(host.as_deref(), default_idx);
            let orig = req.map(|r| String::from_utf8_lossy(&r.line.uri).into_owned());
            resp = self.apply_error_page(
                &self.config.error_pages,
                resp,
                version,
                server,
                orig.as_deref(),
            );
        }
        // LOG 阶段（对照 NGX_HTTP_LOG_PHASE；模块未配置 → None）
        let log_line = match req {
            Some(r) => self.run_log_phase(&conn, r, &resp),
            None => None,
        };
        self.apply_response(conn, &resp, false, log_line);
    }

    // ---- 响应管线 ----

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
        // 0.9 无 keepalive 概念（对照 nginx：0.9 响应后关闭）
        conn.keep_alive = resp.keep_alive && !body_only;
        conn.log_line = log_line;
        self.commit_write(conn);
    }

    /// Write commit (mirrors the ngx_write_chain submission): TLS
    /// encryption → Writing state → Write SQE. Shared by streamed
    /// file chunks and full responses.
    fn commit_write(&mut self, mut conn: HttpConn) {
        conn.write_off = 0;
        // TLS：响应加密（对照 ngx_ssl 写层）——明文先入 rustls 发送
        // 队列（writer），write_tls 加密产出记录；密文经 write_buf
        // 机制发送（Writing 态分发键不变）
        self.encrypt_write_buf(&mut conn);
        conn.state = ConnState::Writing;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_write(nc);
    }

    /// write_buf plaintext → TLS encryption (mirrors ngx_ssl_write;
    /// passthrough without TLS).
    fn encrypt_write_buf(&mut self, conn: &mut HttpConn) {
        if let Some(tls) = conn.tls.as_mut() {
            tls.out_buf.clear();
            tls.write_off = 0;
            {
                let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                {
                    let mut w = rs.writer();
                    let _ = std::io::Write::write_all(&mut w, &conn.write_buf);
                }
                // write_tls 产出记录（对照 ngx_ssl_write 的加密段）
                let r = rs.write_tls(&mut tls.out_buf);
                if r.is_err() {
                    ngx_core::ngx_warn!("tls write error: {}", r.err().unwrap());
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
        let (plan, resp) = (conn.pending_plan.take(), conn.pending_resp.take());
        match (plan, resp) {
            (Some(plan), _) => self.start_proxy(
                conn,
                plan.pass,
                plan.upstream_uri,
                plan.timeouts,
                plan.retry,
            ),
            (None, Some(resp)) => {
                let req = conn.pending_request.take().expect("body 阶段有暂存请求");
                self.finalize_response(conn, &req, resp);
            }
            (None, None) => {
                // 防御：无决议产物（阶段解析恒产出 Proxy 或 Response，
                // 理论不可达）→ 500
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
    ) -> HttpResponse {
        let version = req.line.version;
        let normalized = match normalize(&req.line.uri, req.line.uri_flags) {
            Ok(n) => n,
            // 防御：头部阶段已归一化（此处再失败仅可能为决议产物
            // 缺失路径）→ 400
            Err(_) => return error_page(version, 400, false),
        };
        let path_str = String::from_utf8_lossy(&normalized).into_owned();
        let host = req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let server = self.config.find_server_for(host.as_deref(), default_idx);
        let loc = self.config.find_location(server, &path_str);

        // error_page 后处理（对照 ngx_http_special_response_handler：
        // 状态码命中配置 → 内部错误页/外部重定向；仅一层，
        // 目标自身出错回退内置页——对照 recursive_error_pages off）
        if resp.status >= 400 {
            let err_pages = self.config.effective_error_pages(server, loc);
            if !err_pages.is_empty() {
                resp = self.apply_error_page(err_pages, resp, version, server, Some(&path_str));
            }
        }

        // 响应过滤器链（对照 ngx_http_output_filter：gzip 模块等——
        // 注册表顺序）
        let fctx = FilterCtx {
            req,
            http: &self.config,
            server,
            loc,
        };
        self.registry.run_filters(&fctx, &mut resp);

        // 流式文件 + gzip 适用 → 流式压缩标记（对照 ngx_http_gzip_
        // filter：content_length 清除 → header filter 追加
        // Transfer-Encoding: chunked；文件源保留——读循环增量喂
        // 编码器，常量内存）
        if let Some(f) = &resp.file {
            let gz = self.config.effective_gzip(server, loc);
            let ct = resp
                .headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("Content-Type"))
                .map(|(_, v)| v.as_str());
            // 状态集对照 gzip filter 头过滤链（200/403/404——206
            // Range 不压缩）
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
                // 显式 CL 去除 + chunked 追加（对照 gzip 链的
                // content_length 清除语义）
                resp.headers
                    .retain(|(n, _)| !n.eq_ignore_ascii_case("content-length"));
                resp.headers
                    .push(("Transfer-Encoding".into(), "chunked".into()));
                resp.headers
                    .push(("Content-Encoding".into(), "gzip".into()));
                // Vary（对照 gzip_vary 指令——与 gzip_filter 同语义）
                if gz.vary {
                    resp.headers.push(("Vary".into(), "Accept-Encoding".into()));
                }
                if let Some(ff) = resp.file.as_mut() {
                    ff.gzip_level = Some(gz.comp_level);
                }
            }
            // sendfile 门禁（对照 ngx_http_core_module：缺省 off）——
            // gzip 适用时压缩需用户态拷贝，互斥
            let sf = self.config.effective_sendfile(server, loc);
            if let Some(ff) = resp.file.as_mut() {
                ff.sendfile = sf && ff.gzip_level.is_none();
            }
        }

        // HEAD：空 body + Content-Length = 原始大小（对照 header_only
        // 语义：长度头保留，body 不发；304 例外——无 CL/无 body；
        // 流式文件：长度 = 计划发送字节。已有 CL（静态 200/206 路径）
        // → 就地更新，避免重复头）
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
        let resp = self.postprocess_response(req, resp, self.default_idx_for(&conn));
        // LOG 阶段（对照 NGX_HTTP_LOG_PHASE：ngx_http_log_handler
        // finalize 记录）
        let log_line = self.run_log_phase(&conn, req, &resp);
        let body_only = req.line.version.is_09();
        // 流式文件（对照 ngx_http output filter chain 文件源：
        // io_uring 异步读分块发送）
        if let Some(f) = resp.file.clone() {
            // HEAD / 空文件：仅头部（CL 显式 = len；body 不发）
            if req.line.method == Method::Head || f.len == 0 {
                let mut r = resp;
                r.file = None;
                self.apply_response(conn, &r, body_only, log_line);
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
        f: crate::response::StreamedFile,
        req: &ParsedRequest,
    ) {
        let c_path =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(f.path.as_os_str()))
                .expect("路径无 NUL");
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC, 0) };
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
        // 流式 gzip 编码器构建（失败 → 404——头部已声明
        // Content-Encoding，回退原文会破坏协议）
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
        // splice 零拷贝适用判定（对照 ngx_sendfile 的门禁：非 TLS
        // （加密需用户态拷贝）/ 非 gzip（压缩需拷贝）/ 非 0.9 无头
        // 路径 / 非空体）
        let splice = if f.sendfile && conn.tls.is_none() && !body_only && f.len > 0 {
            let mut fds = [-1i32; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
                // 起点定位（off_in = -1 用 fd 当前位置——Range 场景）
                if f.offset > 0 {
                    unsafe {
                        libc::lseek(fd, f.offset as libc::off_t, libc::SEEK_SET);
                    }
                }
                Some(SpliceSess {
                    pipe_in: fds[1],  // 写端（文件 → 管道目标）
                    pipe_out: fds[0], // 读端（管道 → 客户端源）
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
            gzip: gz_stream,
            gz_done: false,
            splice,
        });
        // 头部（0.9 body_only → 无头部）；body 空 → serialize 即头部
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
        // 存在不可用对等：简单取模轮转（游标共用 last）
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
                None => self.rr_pick_live(idx), // 未知变量 → 回退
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
        // conns/weight 最小（交叉相乘避免浮点；平局取先者）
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
        let remote = conn.peer.ip().to_string();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let lctx = LogCtx {
            req,
            resp,
            remote_addr: &remote,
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
    // Err 变体为大结构（HttpResponse 含流式源字段——错误响应为
    // 小型固定页，尺寸阈值不适用）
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

        // 1. Host 校验（对照 process_request_header：1.1 缺 Host → 400；
        //    重复 Host → 400）
        if req.has_duplicate("host") {
            return Err(err(400));
        }
        let host = req.header("host");
        if v11 && host.is_none() {
            return Err(err(400));
        }
        let _ = host;

        // 2. Transfer-Encoding（对照 TE 分支）
        if let Some(te) = req.header("transfer-encoding") {
            if !v11 {
                return Err(err(400));
            }
            let te_lower = String::from_utf8_lossy(te).to_lowercase();
            if te_lower.trim() != "chunked" {
                return Err(err(501));
            }
            if req.header("content-length").is_some() {
                // CL+TE 并存 → 400（对照 TE+CL 同时出现的拒绝分支）
                return Err(err(400));
            }
            // TE: chunked → 放行（body 阶段按 chunked 模式接收——对照
            // ngx_http_read_client_request_body 的 chunked 分支）
        }

        // 3. Content-Length（对照 CL 分支 + client_max_body_size）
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
                    // 对照 clcf->client_max_body_size（简化：server/
                    // location 级生效；location 级经 loc 参数）
                    let max = server
                        .effective_client_max_body_size(loc, self.config.client_max_body_size);
                    if n > max {
                        // 对照 NGX_HTTP_REQUEST_ENTITY_TOO_LARGE → 413
                        //（强制关闭集）
                        return Err(err(413));
                    }
                    // n > 0：body 阶段（on_read 调用方处理）
                }
            }
        }

        // 4. 方法支持（模块能力聚合查询——对照 handler 分派期语义：
        //    proxy 模块对该 location 接受任意方法（proxy_pass 命中）；
        //    否则 static 只处理 GET/HEAD，其余 NGX_DECLINED → core
        //    层 405；语义校验之后才判定）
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
            // 命名 location（对照 ngx_http_named_location：保留原
            // URI 换 loc_conf 静态服务）。偏差：无 uri_changes 环保护
            let nloc = server
                .locations
                .iter()
                .find(|l| matches!(l.kind, LocationKind::Named) && l.prefix == name);
            let (Some(orig), Some(l)) = (orig_uri, nloc) else {
                // 原 URI 未知（解析错误路径）或命名 location 缺失 →
                // 内置页（对照 "could not find named location" → 500；
                // 此处回退内置页——对照递归防护语义）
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
            let served = static_mod::serve_file(&root, &index, orig.as_bytes(), &sreq);
            if served.status == 200 {
                let mut r = served;
                r.status = final_status;
                r.keep_alive = resp.keep_alive;
                return r;
            }
            // 目标自身出错 → 内置页（递归防护）
            return error_page(version, final_status, resp.keep_alive);
        }

        if ep.target.starts_with('/') {
            // 内部错误页目标（可带 ?args——对照 split_args）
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
            // 内部重定向重匹配 location（对照 ngx_http_internal_redirect）
            let tloc = self.config.find_location(server, &path_str);
            let root = server.effective_root(tloc);
            let index = server.effective_index(tloc);
            let sreq = static_mod::StaticRequest {
                // 对照：错误页强制 GET（HEAD 由外层统一处理）
                method: Method::Get,
                version,
                keep_alive: resp.keep_alive,
                // 简化：错误页不带条件请求/Range 语义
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
            let served = static_mod::serve(&root, &index, &normalized, &sreq);
            if served.status == 200 {
                let mut r = served;
                // 对照 ngx_http_send_header：err_status 恒覆盖 handler 状态
                r.status = final_status;
                r.keep_alive = resp.keep_alive;
                return r;
            }
            // 目标自身出错 → 内置页（递归防护，对照 error_page=1 标志）
            return error_page(version, final_status, resp.keep_alive);
        }

        if ep.target.starts_with("http://") || ep.target.starts_with("https://") {
            // 外部重定向（对照 send_error_page Location 分支）
            let redir = match ep.overwrite {
                Some(c) if (300..400).contains(&c) => c,
                _ => 302,
            };
            let mut r = HttpResponse::new(version, redir);
            r.headers.push(("Location".into(), ep.target.clone()));
            r.keep_alive = resp.keep_alive;
            return r;
        }

        // 其余形式（非 /uri、外部重定向、@name）：不支持 → 内置页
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
        // 强制关闭状态码集（对照 research：400/408/413/414/500/501/505
        // 一律 Connection: close）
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
/// close).
fn decide_keep_alive(req: &ParsedRequest) -> bool {
    let version = req.line.version;
    if version.is_09() {
        return false;
    }
    let conn_header = req
        .header("connection")
        .map(|v| String::from_utf8_lossy(v).to_lowercase());
    match conn_header {
        Some(h) if h.contains("close") => false,
        Some(h) if h.contains("keep-alive") => true,
        _ => version.major == 1 && version.minor >= 1,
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
        // ClientHello::server_name 已归一为 DNS 小写名（IP 形态 → None）
        let sni: Option<String> = client_hello.server_name().map(|n| n.to_lowercase());
        if let Some(name) = sni.as_deref().filter(|n| !n.is_empty()) {
            // 精确/通配（最长后缀/前缀优先——对照 wc_head/wc_tail 链）
            let refs: Vec<&[String]> = self.entries.iter().map(|e| e.plain.as_slice()).collect();
            if let Some(i) = config::match_wildcard_names(&refs, name) {
                return Some(self.entries[i].ck.clone());
            }
            // 正则 server_name（声明序）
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
/// server_name lists). Failure (file read / key mismatch) → Err (the
/// caller degrades to plaintext leniently — deviation kept).
fn build_sni_tls_config(servers: &[ServerConfig]) -> io::Result<Arc<rustls::ServerConfig>> {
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
        // 名列表拆分：非正则（精确/通配）与正则（`~pat` 编译——
        // 大小写规则对照 server_name_regex）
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
    // fallback：无 server_name 条目优先（对照 default_server），否则首条目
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
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(cfg))
}

/// Extract server_name from a ClientHello (SNI extension type 0 —
/// mirrors ngx_ssl_get_server_name's input source; minimal parser:
/// TLS record + handshake header + fixed-length field skipping +
/// extension scan. Truncated/malformed → None (SNI preference
/// absent — fall back to the listener default, mirroring the no-SNI
/// path).
fn parse_client_hello_sni(buf: &[u8]) -> Option<String> {
    // TLS record：ContentType(1)=0x16 handshake + version(2) + length(2)
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if buf.len() < 5 + rec_len {
        return None; // 首读未齐（ClientHello 分段）→ 下次再试
    }
    // Handshake 头：type(1)=1 ClientHello + length(3)
    if buf[5] != 1 {
        return None;
    }
    let hs_len = ((buf[6] as usize) << 16) | ((buf[7] as usize) << 8) | buf[8] as usize;
    if buf.len() < 9 + hs_len {
        return None;
    }
    let mut p = 9;
    // client_version(2) + random(32)（对照 ClientHello 结构——
    // ProtocolVersion 为 uint16）
    p += 2 + 32;
    // session_id（变长）
    let sid_len = *buf.get(p)? as usize;
    p += 1 + sid_len;
    // cipher_suites（变长）
    if p + 2 > buf.len() {
        return None;
    }
    let cs_len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2 + cs_len;
    // compression（变长）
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
            // server_name list：len(2) + 条目（type 0 host_name,
            // len 2, name）——q 跳过 list 长度字段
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
/// 的 nonblock + TCP_NODELAY 设置). Returns -1 on any failure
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
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};

    // make_upstream_socket：成功 fd 必须非阻塞；socket 失败返 -1
    // （fcntl 失败路径无法注入——防御分支经代码审查保障）
    #[test]
    fn make_upstream_socket_nonblock_or_minus_one() {
        let fd = make_upstream_socket(libc::AF_INET);
        assert!(fd >= 0);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0, "fd 应为非阻塞");
        unsafe {
            libc::close(fd);
        }
        // 无效协议族 → socket 失败 → -1（不泄漏 fd）
        assert_eq!(make_upstream_socket(9999), -1);
    }

    // h2 DNS 地址级失败切换的策略门禁（对照 ngx_http_upstream_next
    // 的 next_upstream 类检查）：error 类开启才允许切换；off 关闭。
    #[test]
    fn h2_failover_error_gate() {
        use crate::config::{NextUpstreamPolicy, FT_ERROR, FT_HTTP_502, FT_TIMEOUT};
        // 缺省（error|timeout）→ 允许
        assert!(HttpServer::h2_failover_error_allowed(
            &NextUpstreamPolicy::default()
        ));
        // off（flags 0）→ 禁止
        assert!(!HttpServer::h2_failover_error_allowed(
            &NextUpstreamPolicy {
                flags: 0,
                tries: 0,
                timeout: std::time::Duration::ZERO,
            }
        ));
        // 仅状态类（无 error 位）→ 禁止（connect 失败不属于状态类）
        assert!(!HttpServer::h2_failover_error_allowed(
            &NextUpstreamPolicy {
                flags: FT_HTTP_502 | FT_TIMEOUT,
                tries: 0,
                timeout: std::time::Duration::ZERO,
            }
        ));
        // 仅 error → 允许
        assert!(HttpServer::h2_failover_error_allowed(&NextUpstreamPolicy {
            flags: FT_ERROR,
            tries: 0,
            timeout: std::time::Duration::ZERO,
        }));
    }

    // 回归测试（review P2——h2 DNS 失败切换 fd 双重关闭）：
    // close_fd 关闭后必须复位 fd 为 -1 且幂等——否则 Drop 会对
    // 已释放（可能已被复用）的 fd 数值二次 close。
    #[test]
    fn proxy_session_close_fd_idempotent_no_double_close() {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0);
        let mut sess = ProxySession::dummy();
        sess.fd = fd;

        sess.close_fd();
        assert_eq!(sess.fd, -1, "close_fd 后 fd 必须复位为 -1");
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) },
            -1,
            "原 fd 应已关闭（EBADF）"
        );

        // 模拟 fd 数值复用：新 open 拿回刚释放的编号后，再次
        // close_fd（fd 已 -1）必须是 no-op，不得误关新 fd
        use std::os::unix::io::AsRawFd;
        let reuse = std::fs::File::open("/dev/null").expect("open /dev/null");
        let reuse_fd = reuse.as_raw_fd();
        sess.close_fd();
        assert!(
            unsafe { libc::fcntl(reuse_fd, libc::F_GETFD) } >= 0,
            "二次 close_fd 不得关闭复用了同一编号的新 fd"
        );
    }

    // Drop 路径同一不变量：携带真实 fd 的会话 drop 后 fd 已关闭，
    // 且内部复位保证不会重复关闭。
    #[test]
    fn proxy_session_drop_closes_fd_once() {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0);
        {
            let mut sess = ProxySession::dummy();
            sess.fd = fd;
            assert_eq!(sess.fd, fd);
        } // drop → close_fd
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) },
            -1,
            "drop 后 fd 应已关闭"
        );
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
                sendfile: None,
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
        // chunked 响应解码（对照流式 proxy 的客户端 framing）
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
                // 终止块（trailer 段读到空行止）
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

        // 目录 → index.html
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
        // HEAD：读状态行+头即完（Content-Length 声明大小但无 body 字节）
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

        // 同一连接两个顺序请求（1.1 默认 keep-alive）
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // keep-alive 请求 → 响应正常
        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        // 空闲 > 1s → 服务端关闭（EOF——对照 ngx_close_connection）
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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

        // 响应后连接已关（EOF）——顺序第二请求不可复用
        let mut extra = [0u8; 1];
        assert_eq!(s.read(&mut extra).unwrap(), 0, "0 → 响应后关闭连接");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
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

        // 服务端应关闭连接：后续读到 EOF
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
        // 无 Host 头的 1.1 请求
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

        // HTTP/0.9：无版本串、无 header；响应只有 body，随后关闭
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

        // %2e%2e 解码为 ".." 且越过根 → DotDotOverflow → 400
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

        // CL>0 body discard 已支持；POST → 405（方法校验，对照
        // static module POST 拒绝；CL 校验先通过——语义码序）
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
        // TE: chunked 已放行（body 阶段接收）；static + POST →
        // 方法校验 405（对照语义校验先于 handler 分派）。非法 TE 仍 501。
        let root = test_root("chunked");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 405);

        // 非法 TE（非 chunked）→ 501（TE 校验先于方法判定）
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
        // 请求跨多个 TCP 分片（增量解析管线端到端验证）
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
        // 多连接轮转：slab 槽位复用与世代失效机制端到端验证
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
            drop(s); // 触发对端关闭路径（res==0）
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

        // 两个请求（200 + 404），带 referer/UA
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
        jh.join().unwrap(); // run() 退出前 flush_log

        let content = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "日志行数: {:?}", lines);

        // 第一行：200 + referer/UA + body_bytes=11
        let l0 = lines[0];
        assert!(l0.contains(r#""GET /hello.txt HTTP/1.1" 200 11"#), "{}", l0);
        assert!(l0.contains(r#""http://ref.example/""#), "{}", l0);
        assert!(l0.contains(r#""test-agent/1.0""#), "{}", l0);
        assert!(l0.starts_with("127.0.0.1 - - ["), "{}", l0);

        // 第二行：404 + 缺失头 → "-"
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
        // 注入 log_format 定义（对照 parse_log_format 编译产物）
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
        // 日志路径不可打开（目录不存在）→ warn 并禁用，服务器照常服务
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

    // ---- 静态增强端到端 ----

    #[test]
    fn dir_redirect_301_end_to_end() {
        let root = test_root("e2e301");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("index.html"), b"idx").unwrap();
        let (jh, handle, addr) = spawn(&root);

        // /sub（无尾斜杠）→ 301 + Location: /sub/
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

        // 取 hello.txt 的 mtime → If-Modified-Since（exact 语义 → 304）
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
        // 304 无 Content-Length（对照 clear_content_length）
        assert!(!headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-length")));
        // Last-Modified 保留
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

        // hello.txt = "hello world"（11 字节）；bytes=0-4 → "hello"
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

    /// Multi-range Range → 206 multipart/byteranges e2e (mirrors
    /// ngx_http_range_multipart_header/body)
    #[test]
    fn range_multi_multipart_end_to_end() {
        let root = test_root("e2e206multi");
        let (jh, handle, addr) = spawn(&root);

        // hello.txt = "hello world"（11 字节）；bytes=0-4,6-10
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
        // 1 MiB 可识别内容（块序校验：每 4KiB 段首字节 = 段号）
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
        // keepalive：同连接第二请求（流式完成后连接复用）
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
        // EOF（无 body）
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

        // etag on → 响应带 ETag
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        let etag = resp.header("etag").expect("ETag 头").to_string();
        assert!(etag.starts_with('"') && etag.ends_with('"'));

        // If-None-Match 匹配 → 304（新连接：首请求 Connection: close
        // 已令服务端写后关闭）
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

    // ---- error_page 端到端 ----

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
                sendfile: None,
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
            sendfile: None,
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
        // 无 "=" → 保留原错误码（对照 err_status 恒覆盖 handler 状态）
        assert_eq!(resp.status, 404);
        assert_eq!(resp.body, b"custom not found page");
        // 目标文件扩展名推断 Content-Type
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
        // 外部目标 → 302（overwrite 非 3xx 缺省）+ Location
        assert_eq!(resp.status, 302);
        assert_eq!(resp.header("Location"), Some("http://example.com/404"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_page_target_missing_falls_back_builtin() {
        // 目标自身 404 → 内置错误页（递归防护，对照 error_page=1）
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
        // 内置页含 anginx 签名（对照 special_response 格式）
        assert!(String::from_utf8_lossy(&resp.body).contains("404 Not Found"));

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_page_parse_error_400() {
        // http 级 error_page 400：解析错误（无效方法）也走自定义页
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

    // ---- 请求体（discard）端到端 ----

    fn body_config(root: &Path, max_body: Option<u64>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
                sendfile: None,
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
            sendfile: None,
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
        // 请求行+header+body 全在同一 chunk（consumed 偏移区分验证）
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
        // header 与 body 分多次读到达（body 阶段跨 read 累计）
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
        // client_max_body_size 4：CL 10 → 413 + 强制关闭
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
        // body 读尽后 keepalive 下一请求正常（解析管线重置验证）
        let root = test_root("bodyka");
        let (jh, handle, addr) = spawn_config(body_config(&root, None));

        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\nworld")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        assert_eq!(read_message(&mut r).status, 200);

        // 同连接第二请求（无 body）
        s.write_all(b"GET /index.html HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"<h1>index</h1>");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- alias 端到端 ----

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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    kind: LocationKind::Prefix,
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
                    sendfile: None,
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // /images/a.txt → alias 目录内 a.txt（前缀替换）
        let mut s = connect(addr);
        s.write_all(b"GET /images/a.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"alias body");

        // /images/（目录）→ alias 目录 index（继承 server 级 index）
        let mut s2 = connect(addr);
        s2.write_all(b"GET /images/ HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"alias index");

        // location 外 → root 路径（对照 root/alias 双路径分派）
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    kind: LocationKind::Regex,
                    regex: Some(crate::config::compile_regex(r"^/img/(.+)$", false).unwrap()),
                    prefix: r"^/img/(.+)$".into(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    // $1 捕获变量（PathBuf 承载模板文本）
                    alias: Some(PathBuf::from(format!("{}/$1", picdir.display()))),
                    try_files: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: None,
                    proxy_timeout: Default::default(),
                    keepalive_timeout: None,
                    sendfile: None,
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

        // 未命中文件 → 404（捕获展开路径不存在）
        let mut s2 = connect(addr);
        s2.write_all(b"GET /img/nope.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        assert_eq!(read_message(&mut r2).status, 404);

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- location 正则/精确端到端（对照 find_location 选择算法） ----

    #[test]
    fn regex_and_exact_location_end_to_end() {
        let root = test_root("regrx");
        let rroot = root.join("rroot");
        let eroot = root.join("eroot");
        fs::create_dir_all(&rroot).unwrap();
        fs::create_dir_all(&eroot).unwrap();
        // root 语义：文件 = root + 完整 uri（前缀剥离属 alias）——
        // /r/hello.txt 经 regex location（root=rroot）→ rroot/r/hello.txt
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
                sendfile: None,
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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

        // 前缀 "/"（无更特异匹配）→ server root
        let resp = get("/hello.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        // 正则 ^/r/ 胜过前缀 "/" → rroot
        let resp = get("/r/hello.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"regex body");
        // 精确 = /exact.txt 即刻胜出 → eroot
        let resp = get("/exact.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"exact body");
        // 正则命中但文件缺失 → 404（rroot 内）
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
        // root + 完整 uri：/priv/a.txt 经 ^~ location（root=pt）→ pt/priv/a.txt
        fs::create_dir_all(pt.join("priv")).unwrap();
        fs::write(pt.join("priv").join("a.txt"), b"prefer body").unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![
                    LocationConfig {
                        concat: Default::default(),
                        sub_filter: Default::default(),
                        kind: LocationKind::Regex,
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
                        sendfile: None,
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
                        sendfile: None,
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

        // ^~ /priv/ 跳过正则（对照 noregex）→ pt
        let resp = get("/priv/a.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"prefer body");
        // 无 ^~ 前缀命中 → 正则 \.txt$ → rt
        let resp = get("/other.txt");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"regex other");

        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- HTTP/1.1 pipelining e2e（对照 ngx_http_keepalive_handler） ----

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
            // 转发的上游请求：body 恰为 "payload"（CL 截断——不含请求 2 字节）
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
        // 请求 2 经重喂解析（static → root 不存在 → 404）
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
        // 请求 1：/up 不存在 → 404（chunked body 丢弃语义照走）
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 404);
        // 请求 2：终止块后字节重喂 → 正常服务
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"hello world");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    // ---- try_files 端到端 ----

    fn try_files_config(root: &Path, tf: Vec<String>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                default_server: false,
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    if_modified_since: None,
                    kind: LocationKind::Prefix,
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
                    sendfile: None,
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
                sendfile: None,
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
            sendfile: None,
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

        // $uri 命中：/hello.txt
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");

        // $uri/ 命中：/subdir（目录）→ 目录处理 → index
        let mut s2 = connect(addr);
        s2.write_all(b"GET /subdir HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"idx");

        // 末位 fallback：/missing → 内部重定向 /index.html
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

        // $uri 命中 → 200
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

        // 字面路径首位命中（非 $uri 形式参与 stat）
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

        // 命名 location 不存在 → 500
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
            sendfile: None,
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // try_files @fallback：/x 主 root miss → 命名 loc root 服务原 URI
        let mut s = connect(addr);
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"FALLBACK");

        // error_page 404 @notfound：/missing.html → try_files 兜底 404
        // → 命名 loc 服务原 URI（状态 404 恒覆盖）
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

    // ---- gzip 端到端 ----

    #[test]
    fn gzip_end_to_end() {
        let root = test_root("gzip");
        // 200 字节可压缩内容（>= 缺省 min_length 20；text/html 命中
        // 缺省 gzip_types）
        let original: Vec<u8> = std::iter::repeat_n(b'a', 200).collect();
        fs::write(root.join("page.html"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // Accept-Encoding: gzip → Content-Encoding: gzip + 压缩 body
        let mut s = connect(addr);
        s.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert!(resp.body.len() < original.len(), "重复内容应显著压缩");
        // 解压验证
        let mut dec = flate2::read::GzDecoder::new(&resp.body[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
        assert_eq!(out, original);
        // 对照 gzip 链：CL 清除 → Transfer-Encoding: chunked
        //（流式压缩长度不可预知）
        assert_eq!(resp.header("Transfer-Encoding"), Some("chunked"));
        assert_eq!(resp.header("Content-Length"), None);

        // 无 Accept-Encoding → 不压缩
        let mut s2 = connect(addr);
        s2.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.header("Content-Encoding"), None);
        assert_eq!(resp2.body, original);

        // HEAD + AE gzip → 不压缩（无 body 语义），CL = 原始长度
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
        // 100KB 重复内容（> 8KB 读缓冲 → 多块）
        let original: Vec<u8> = b"abcdefgh".iter().copied().cycle().take(102400).collect();
        fs::write(root.join("big.html"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // 全量 GET + AE → chunked 流式压缩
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

        // Range 请求 → 206 不压缩（对照 vendor status 集）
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
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                sendfile: Some(true),
                listen: "127.0.0.1:0".parse().unwrap(),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // 无 AE → 不压缩 → splice 路径：字节精确
        let mut s = connect(addr);
        s.write_all(b"GET /big.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, original, "splice 交付字节不一致");

        // Range → 206 splice（lseek 起点）精确
        let mut s2 = connect(addr);
        s2.write_all(b"GET /big.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=100-199\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r2 = BufReader::new(s2);
        let resp2 = read_message(&mut r2);
        assert_eq!(resp2.status, 206);
        assert_eq!(resp2.body, &original[100..200], "splice Range 不一致");

        // AE gzip → gzip 适用 → 互斥（压缩路径，非 splice）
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
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                sendfile: None,
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // 压缩 → Vary: Accept-Encoding
        let mut s = connect(addr);
        s.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert_eq!(resp.header("Vary"), Some("Accept-Encoding"));

        // 未压缩（无 AE）→ 无 Vary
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
                sendfile: None,
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        }
        let one = || Some(vec![("foo".to_string(), "foobar".to_string())]);

        // 单 server 实例化 + 启动（4 场景各自独立端口）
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
                sendfile: None,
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

        // A：once 缺省 on——仅首处替换（流式文件物化 + CL 重算）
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
        // HEAD：不替换——CL 保留原始文件长度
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

        // B：once off——全部替换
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

        // C：缺省 types（text/html）——text/plain 不替换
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

        // D：sub_filter_types 显式 text/plain——替换生效（once 缺省 on）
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
                    server_name: vec![],
                    default_server: false,
                    root: root.to_path_buf(),
                    index: vec!["index.html".into()],
                    locations: vec![LocationConfig {
                        concat,
                        sub_filter: Default::default(),
                        kind: LocationKind::Prefix,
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
                        sendfile: None,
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
                    sendfile: None,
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
                sendfile: None,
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

        // A：合并交付（delimiter 间隔 + Content-Type 取首文件）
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
        // Last-Modified 存在（最新 mtime）
        assert!(resp.header("Last-Modified").is_some());
        handle.stop();
        jh.join().unwrap();

        // B：unique 去重（同文件仅合并一次）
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

        // C：unique off → 不去重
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

        // D：缺失文件 → 404（对照子请求失败整体失败）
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

        // E：concat off → 回落静态服务（/c/anything 无实体文件 → 404）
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
        // 半关闭写端 → 对端读到 EOF（UntilClose 帧判定）
        let _ = stream.shutdown(std::net::Shutdown::Write);
        // 排空对端余量（不阻塞：短超时）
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
        Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
                        sendfile: None,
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
                sendfile: None,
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
            sendfile: None,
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
        // 帧化：CL（非 TE）
        assert_eq!(resp.header("Content-Length"), Some("7"));
        assert_eq!(resp.header("Transfer-Encoding"), None);

        // 上游收到的请求：$proxy_host（非缺省端口 → host:port）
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
        // 变量模板展开（对照 ngx_http_script 的 proxy_pass 编译段
        // 求值）：$uri/$request_method/$host/$http_*/$scheme/
        // $remote_addr 全形态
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
    fn proxy_pass_variable_uri_args_passthrough() {
        // 模板无 ? 时原始参数照旧透传（对照 proxy_pass 文档语义：
        // URI 含 ? 才截断参数）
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
        // 客户端头：Host 替换为 $proxy_host；Connection 不透传；
        // 普通头转发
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
        // Host 替换
        assert!(
            fwd.contains(&format!("Host: 127.0.0.1:{}\r\n", backend_addr.port())),
            "{}",
            fwd
        );
        assert!(!fwd.contains("client.example"));
        // 普通头转发（小写 casing 偏差）
        assert!(fwd.contains("x-custom: v\r\n"), "{}", fwd);
        // Connection：客户端的不透传，代理层重建 close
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
        // chunked 解码 → CL 重新帧化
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
        // 上游对 HEAD 回 CL 头但不回 body（对照 header_only）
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
        // CL 透传（对照 nginx：HEAD 响应保留上游 CL）；无 body
        assert!(headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("content-length") && v == "5"));
        let _ = backend_rx.recv().unwrap();
        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn proxy_502_on_connect_refused() {
        // 先占后放端口 → connect 拒绝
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
                // 非法前缀、无 LF、保持连接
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
        // location /api/ + proxy_pass http://…/ → 前缀替换
        // （对照 ngx_http_proxy_create_request：plcf->uri + uri[loc_len..]）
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
        // server 级 proxy_pass，location 未配置 → 继承生效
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

    /// DnsCache round-robin + TTL (mirrors ngx_resolver cache
    /// semantics).
    #[test]
    fn dns_cache_rotation_and_ttl() {
        let mut c = DnsCache::new();
        let a1: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let a2: SocketAddr = "127.0.0.2:80".parse().unwrap();
        // 缺失 → None
        assert!(c.pick("nope").is_none());
        // 多地址轮询
        c.insert("h.example", vec![a1, a2], None);
        let (s1, n1) = c.pick("h.example").expect("命中");
        let (s2, _n2) = c.pick("h.example").expect("命中");
        let (s3, _n3) = c.pick("h.example").expect("命中");
        assert_eq!(n1, 2, "地址数 = peer_tries 预算");
        assert_ne!(s1, s2, "轮询应交替");
        assert_eq!(s3, s1, "第三拍回到首地址（模轮转）");
        // 单地址 → 恒同
        let mut c2 = DnsCache::new();
        c2.insert("one", vec![a1], None);
        assert_eq!(c2.pick("one").unwrap().0, a1);
        assert_eq!(c2.pick("one").unwrap().0, a1);
        // TTL 过期 → 清除（None）——逐条目 TTL（valid=/响应 TTL）
        let mut expired = DnsCache::new();
        expired.insert("x", vec![a1], Some(std::time::Duration::ZERO));
        assert!(expired.pick("x").is_none(), "TTL 0 → 立即过期");
        // 空列表不入缓存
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
                sendfile: None,
                sub_filter: Default::default(),
                resolver: None,
                resolver_timeout: None,
                max_ranges: None,
                next_upstream: None,
                next_upstream_tries: None,
                next_upstream_timeout: None,
            }
        }
        // 无标志 → 声明序首个
        let servers = vec![
            sc("127.0.0.1:80", false),
            sc("127.0.0.1:80", false),
            sc("127.0.0.2:80", false),
        ];
        assert_eq!(compute_default_server_idx(&servers), vec![0, 2]);
        // 标志 server（第二个声明）取代声明序缺省
        let servers = vec![
            sc("127.0.0.1:80", false),
            sc("127.0.0.1:80", true),
            sc("127.0.0.2:80", false),
        ];
        assert_eq!(compute_default_server_idx(&servers), vec![1, 2]);
        // 标志在首声明 → 不变
        let servers = vec![sc("127.0.0.1:80", true), sc("127.0.0.1:80", false)];
        assert_eq!(compute_default_server_idx(&servers), vec![0]);
        // :0 ephemeral → 每声明独立槽位
        let servers = vec![sc("127.0.0.1:0", false), sc("127.0.0.1:0", true)];
        assert_eq!(compute_default_server_idx(&servers), vec![0, 1]);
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
        // 无失败记录 → 入选
        assert!(!peer_excluded(&PeerHealth::default(), &srv));
        // fails < max_fails → 入选
        let h = PeerHealth {
            fails: 1,
            down_since: Some(std::time::Instant::now()),
        };
        assert!(!peer_excluded(&h, &srv));
        // fails >= max_fails 且窗口内 → 剔除
        let h = PeerHealth {
            fails: 2,
            down_since: Some(std::time::Instant::now()),
        };
        assert!(peer_excluded(&h, &srv));
        // 窗口过期（checked 早于 fail_timeout）→ 恢复入选
        let old = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(20))
            .unwrap();
        let h = PeerHealth {
            fails: 2,
            down_since: Some(old),
        };
        assert!(!peer_excluded(&h, &srv));
        // down 标志恒剔除（即便无失败）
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
        // 两后端各自应答可区分字节（'A'/'B'）——粘性 → 三请求同字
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
        // 已知向量：FNV-1a 32("a") = 0xE40C292C（公认测试向量）
        assert_eq!(HttpServer::fnv1a(b"a"), 0xE40C292C);
    }

    /// upstream down-flag exclusion (mirrors get_peer's peer->down
    /// branch): group [A down, B alive] → all requests reach B; A's
    /// port being unreachable is also never selected.
    #[test]
    fn upstream_down_flag_excluded() {
        // 不可达端口（bind 即弃——连接拒绝）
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
                server_name: vec![],
                default_server: false,
                root: PathBuf::from("/nonexistent-proxy-test"),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::Prefix,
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
                    sendfile: None,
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
                sendfile: None,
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
                        down: true, // 恒剔除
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
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(cfg);
        let mut s = TcpStream::connect(addr).unwrap();
        // 两请求均达存活 B（down 的 A 永不被选——无重试延迟）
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
        // 双连接后端（spawn_backend 为一次性 accept——字面 host 无
        // upstream 池，每请求新开上游连接；线程退出即关 listener）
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
        // 请求 1（首解析：异步作业 → 缓存 → 轮询/失败切换）
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200, "localhost 解析应可达（含 ::1 失败切换）");
        assert_eq!(resp1.body, b"ok");
        // 请求 2（缓存命中直连路径）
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
        // 100KiB 分 16 块的上游 chunked 响应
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
        // 等权 → 严格交替（保持原取模轮询行为）
        let w2 = [1u32, 1];
        let mut st = RrGroup::new(&[srv(1), srv(1)]);
        let seq: Vec<usize> = (0..6).map(|_| rr_pick(&w2, &mut st)).collect();
        assert_eq!(seq, vec![0, 1, 0, 1, 0, 1]);

        // weight 2:1 → 3 周期内 A 占 2（nginx 加权轮询分布）
        let w21 = [2u32, 1];
        let mut st = RrGroup::new(&[srv(2), srv(1)]);
        let picks: Vec<usize> = (0..12).map(|_| rr_pick(&w21, &mut st)).collect();
        let a = picks.iter().filter(|&&i| i == 0).count();
        let b = picks.iter().filter(|&&i| i == 1).count();
        assert_eq!((a, b), (8, 4), "picks: {:?}", picks);

        // 三服务器 1:1:2 → 份额与权重成比例
        let w = [1u32, 1, 2];
        let mut st = RrGroup::new(&[srv(1), srv(1), srv(2)]);
        let picks: Vec<usize> = (0..40).map(|_| rr_pick(&w, &mut st)).collect();
        let c = [0, 1, 2].map(|k| picks.iter().filter(|&&i| i == k).count());
        assert_eq!(c, [10, 10, 20], "counts: {:?}", c);
    }

    #[test]
    fn proxy_upstream_round_robin() {
        // 两后端组（等权加权轮询 = 交替）：请求 1 → A，请求 2 → B；
        // 同连接 keepalive 复用验证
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

        // 请求 1 → servers[0]（A）
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"A");
        // 请求 2 → servers[1]（B）——同连接 keepalive
        s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.body, b"B");

        // Host 头 = upstream 组名（对照 set_vars(&url)：URL host 原样）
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
        let srv = |names: &[&str], root: &Path| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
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
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        // 默认 server = 第一个（无 server_name）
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
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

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
            sendfile: None,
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
            sendfile: None,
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

    // ---- chunked 请求体 e2e ----

    #[test]
    fn chunked_request_static_discarded() {
        // TE: chunked 请求体（分片写触发 Continue 路径）→ static 丢弃
        let root = test_root("chunked_static");
        let (jh, handle, addr) = spawn(&root);
        let mut s = connect(addr);
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        s.flush().unwrap();
        // 头先到（Continue 路径），body 后到（完成路径）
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
        // proxy 场景：chunked 解码后按 CL 转发（对照
        // proxy_request_buffering 默认 on 语义）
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
        // 首块 size 行非法（非 hex）
        // 首块 size 行非法（非 hex）；GET（方法校验先于 body 阶段）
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
        // client_max_body_size 超限（按原始累积长度近似）
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),
            if_modified_since: Default::default(),
            servers: vec![ServerConfig {
                sub_filter: Default::default(),
                if_modified_since: None,
                listen: "127.0.0.1:0".parse().unwrap(),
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
                sendfile: None,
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
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);
        let mut s = connect(addr);
        // 原始累积 20 字节 > 4 → 413；GET（方法校验先于 body 阶段）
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
    fn proxy_read_timeout_504() {
        // 后端慢响应（1.5s）+ read 超时 200ms → 504（对照
        // proxy_read_timeout → NGX_HTTP_GATEWAY_TIME_OUT）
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
                sendfile: None,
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
            sendfile: None,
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
        // upstream keepalive：两客户端请求（同连接）复用同一上游连接
        // （count=1 后端：若未复用则第二请求拿不到响应）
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

        // 请求 1（新上游连接）
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"ok");
        // 请求 2（复用池中的上游连接）
        s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"ok");

        // 同一上游连接收到两个请求
        let m1 = String::from_utf8_lossy(&backend_rx.recv().unwrap()).into_owned();
        let m2 = String::from_utf8_lossy(&backend_rx.recv().unwrap()).into_owned();
        assert!(m1.starts_with("GET /a HTTP/1.1\r\n"), "{}", m1);
        assert!(m2.starts_with("GET /b HTTP/1.1\r\n"), "{}", m2);
        // keepalive 请求头（对照 keepalive 配置形态）
        assert!(m1.contains("Connection: keep-alive\r\n"), "{}", m1);
        assert!(m2.contains("Connection: keep-alive\r\n"), "{}", m2);
        // Host = 组名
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
            // 连接 1：应答 → 立即关闭（后端侧 FIN——池中连接变陈旧）
            let (mut s, _) = listener.accept().unwrap();
            let _ = read_upstream_request_opt(&mut s);
            let _ = s.write_all(&resp);
            let _ = s.flush();
            drop(s);
            let _ = closed_tx.send(None);
            // 连接 2（重试新连接）：正常应答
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

        // 请求 1（新上游连接）→ 正常
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp1 = read_message(&mut r);
        assert_eq!(resp1.status, 200);
        assert_eq!(resp1.body, b"ok");
        // 等后端关闭连接 1（池中 fd 已成陈旧死连接）
        closed_rx.recv().unwrap();
        // 请求 2：复用死连接失败 → 重试新连接（对照 stale 竞态）
        s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp2 = read_message(&mut r);
        assert_eq!(resp2.status, 200, "死连接应静默重试而非 502");
        assert_eq!(resp2.body, b"ok");
        // 重试连接收到重放的请求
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
            // 第一台：接受即关闭（请求头未达 EOF）
            let (s, _) = dead_l.accept().unwrap();
            drop(s);
        });
        std::thread::spawn(move || {
            // 第二台：正常应答 + 收到请求的信号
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
                sendfile: None,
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
            sendfile: None,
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
        // ClientHello flush（new 后已入队——不刷则双向死锁）
        client.write_tls(&mut *stream).unwrap();
        loop {
            // 提取已解密明文（rustls Reader 非阻塞——WouldBlock = 暂无）
            let mut r = client.reader();
            match std::io::Read::read_to_end(&mut r, &mut buf) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("tls plaintext: {}", e),
            }
            if !sent_request && !client.is_handshaking() {
                // 握手完成 → 发请求（先于阻塞读——第二请求场景下
                // 若先读则双向等待死锁）
                let mut w = client.writer();
                std::io::Write::write_all(&mut w, request).unwrap();
                sent_request = true;
                client.write_tls(&mut *stream).unwrap();
                continue;
            }
            if sent_request {
                // 完整性判定：头块 + CL body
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
                // EOF：收尾处理（无 close_notify 场景）
                let _ = client.process_new_packets();
                let mut r = client.reader();
                let _ = std::io::Read::read_to_end(&mut r, &mut buf);
                break;
            }
            client.read_tls(&mut &tmp[..n]).unwrap();
            client.process_new_packets().unwrap();
            // process 产出的握手消息回写（对照 wants_write 语义）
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
        // 同一 TLS 连接两请求（keep-alive：握手后明文管线复用）
        let (jh, handle, addr) = tls_test_server("tlska");
        let (mut stream, mut client) = tls_client(addr);
        let (status1, body1) = tls_exchange(
            &mut stream,
            &mut client,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(status1, 200);
        assert_eq!(body1, b"hello world");
        // 第二请求：同一 TLS 连接复用（tls_exchange 幂等——握手已
        // 完成时首循环即发请求）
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

        // 服务端关连接：close_notify 记录应先于 FIN 到达
        let mut tmp = [0u8; 4096];
        let mut closed = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !closed && std::time::Instant::now() < deadline {
            // 粘性状态先行检查（exchange 期间可能已处理 alert）
            closed = client.process_new_packets().unwrap().peer_has_closed();
            if closed {
                break;
            }
            match stream.read(&mut tmp) {
                Ok(0) => break, // EOF 且无 close_notify
                Ok(n) => {
                    client.read_tls(&mut &tmp[..n]).unwrap();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break, // 读超时
                Err(e) => panic!("tls read: {}", e),
            }
        }
        assert!(closed, "未收到 close_notify");
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlscn"));
    }

    // ---- HTTP/2 e2e（curl --http2 驱动；Linux curl + nghttp2） ----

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
                server_name: vec![],
                default_server: false,
                root: root.clone(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::Prefix,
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
                    sendfile: None,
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
                sendfile: None,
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
            sendfile: None,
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
            // 第一流收尾（fd 入池）先行于第二流取池
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        // 双请求均经**同一**上游连接（后端仅 accept 一次；若第二流
        // 新建连接则收不到第二请求）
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
        // 每流独立上游连接（偏差：无池复用）→ 双连接后端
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
                pass: ProxyPassConfig {
                    host: "127.0.0.1".into(),
                    port: 80,
                    uri: None,
                },
                upstream_uri: Vec::new(),
                timeouts: Default::default(),
                retry: Default::default(),
                body: Vec::new(),
                priority: StreamPriority {
                    dependency: dep,
                    weight,
                    exclusive: false,
                    // 测试语境：统一 rank 1（rel = weight/256 模拟
                    // 根之子公式）；rank 序另案验证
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
        // A(3, 无依赖, w1)、B(5, 依赖 3, w1)、C(7, 无依赖, w16)
        sh.queue.push_back(queued(3, 0, 1));
        sh.queue.push_back(queued(5, 3, 1));
        sh.queue.push_back(queued(7, 0, 16));
        // C 权重最高且无依赖
        assert_eq!(sh.take_next_queued().unwrap().stream_id, 7);
        // B 依赖 3 仍在队列 → 阻塞；A 可跑
        assert_eq!(sh.take_next_queued().unwrap().stream_id, 3);
        // A 取出后 B 依赖满足
        assert_eq!(sh.take_next_queued().unwrap().stream_id, 5);
        assert!(sh.take_next_queued().is_none());

        // 循环依赖（1↔2）→ FIFO 队首兜底（防死锁）
        let mut sh2 = H2Shared::new();
        sh2.queue.push_back(queued(1, 2, 1));
        sh2.queue.push_back(queued(2, 1, 1));
        assert_eq!(sh2.take_next_queued().unwrap().stream_id, 1);
        assert_eq!(sh2.take_next_queued().unwrap().stream_id, 2);

        // rank 序：浅层胜（对照 rank 升序——深层高 rel 亦不让）
        let mut sh3 = H2Shared::new();
        sh3.queue.push_back(queued_rank(11, 0, 2, 1.0)); // 深层 rel 高
        sh3.queue.push_back(queued_rank(13, 0, 1, 1.0 / 256.0)); // 浅层
        assert_eq!(sh3.take_next_queued().unwrap().stream_id, 13);
        assert_eq!(sh3.take_next_queued().unwrap().stream_id, 11);

        // 同 rank：rel_weight 大者先（对照 rel_weight 降序）
        let mut sh4 = H2Shared::new();
        sh4.queue.push_back(queued_rank(21, 0, 1, 0.5));
        sh4.queue.push_back(queued_rank(23, 0, 1, 2.0));
        assert_eq!(sh4.take_next_queued().unwrap().stream_id, 23);
        assert_eq!(sh4.take_next_queued().unwrap().stream_id, 21);
    }

    #[test]
    fn h2c_multiplexed_requests() {
        // 单连接双请求（多路复用）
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
        // POST + body（proxy 缺位下 static 405——验证请求完整到达且
        // body 不破坏流）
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
        // static + POST → 405 内置页
        assert!(body.contains("405"), "{:?}", body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tls_alpn_h2_get() {
        // TLS ALPN 协商 h2
        let (jh, handle, addr) = tls_test_server("tlsalpn");
        let url = format!("https://{}/hello.txt", addr);
        let body = curl_h2(&["--insecure", "--http2"], &url);
        assert!(body.contains("hello world"), "TLS h2 响应异常: {:?}", body);
        handle.stop();
        jh.join().unwrap();
        let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlsalpn"));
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
        // server_name 扩展数据：list(len2 + entry(type1 + len2 + name))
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
        ch.extend_from_slice(&[3, 3]); // client_version(2)（uint16）
        ch.extend_from_slice(&[0u8; 32]); // random
        ch.push(0); // session_id len
        ch.extend_from_slice(&[0, 2, 0x00, 0x2f]); // cipher_suites(2)
        ch.extend_from_slice(&[1, 0]); // compression
        ch.extend_from_slice(&((ext_data.len() + 4) as u16).to_be_bytes()); // extensions len（含 type/len 头）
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
        // 截断（record 声明长度超出实收）→ None（分段 ClientHello 重试）
        assert_eq!(parse_client_hello_sni(&buf[..buf.len() - 5]), None);
        // 非 handshake record → None
        assert_eq!(
            parse_client_hello_sni(&[0x17, 3, 3, 0, 5, 0, 0, 0, 0, 0]),
            None
        );
        // 空缓冲 → None
        assert_eq!(parse_client_hello_sni(&[]), None);
    }

    #[test]
    fn tls_sni_multi_cert_selection() {
        let cert_a = rcgen::generate_simple_self_signed(vec!["alpha.local".to_string()]).unwrap();
        let cert_w = rcgen::generate_simple_self_signed(vec!["wild.local".to_string()]).unwrap();
        let cert_f =
            rcgen::generate_simple_self_signed(vec!["fallback.local".to_string()]).unwrap();
        // 最长后缀/尾通配/正则用例证书（对照 wc_head/wc_tail 链 +
        // 正则 server_name）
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
        let server = |names: Vec<&str>, cert: PathBuf, key: PathBuf| ServerConfig {
            sub_filter: Default::default(),

            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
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
            sendfile: None,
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
                server(vec![], cf, kf), // fallback（default_server 语义）
                server(vec!["*.sub.deep.local"], cds, kds), // 最长后缀胜者
                server(vec!["*.deep.local"], cd, kd), // 短后缀
                server(vec!["tailwild.*"], ct, kt), // 尾通配
                server(vec!["~^regex\\.sni$"], cr, kr), // 正则
            ],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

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

        check_cert("alpha.local", &cert_a.cert); // 精确匹配
        check_cert("x.wild.local", &cert_w.cert); // 首段通配
        check_cert("no.match.local", &cert_f.cert); // 未命中 → fallback
        check_cert("localhost", &cert_f.cert); // 未注册名 → fallback
                                               // 最长后缀优先（对照 wc_head 链）：*.sub.deep.local 胜过
                                               // *.deep.local
        check_cert("x.sub.deep.local", &cert_ds.cert);
        check_cert("y.deep.local", &cert_d.cert);
        // 尾通配 prefix.*（对照 wc_tail）
        check_cert("tailwild.example", &cert_t.cert);
        // 正则 server_name（对照 ngx_http_core_server_name 正则）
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
        let server = |names: Vec<&str>, root: PathBuf, cert: PathBuf, key: PathBuf| ServerConfig {
            sub_filter: Default::default(),
            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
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
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        };
        // 声明序：B 首（无名字 → listener 默认）+ A 次（SNI 命中目标）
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
            sendfile: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        });
        let (jh, handle, addr) = spawn_config(config);

        // 自定义 SNI 客户端（对照 tls_client——ServerName 参数化）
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

        // SNI 命中 → Host 未命中请求走 A（SNI server 偏好）
        let (mut stream, mut client) = tls_client_sni("sni-a.local");
        let (status, body) = tls_exchange(&mut stream, &mut client, req);
        assert_eq!(status, 200);
        assert_eq!(body, b"A-body", "SNI 命中 server 应为默认");

        // SNI 未命中 → listener 默认（首声明 B）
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
}

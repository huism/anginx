//! Reverse-proxy upstream machinery: session/phases/stream
//! state, peer meta and health, weighted round-robin /
//! least-conn / ip-hash scheduling, the idle-connection pool,
//! and the whole proxy state machine (cf. ngx_http_upstream.c/.h
//! + ngx_http_upstream_round_robin.c).
use super::conn::SYNC_WRITE_MAX;
use super::deadline::DeadlineKind;
use super::dns::{DnsJob, DnsWait};
use super::request::decide_keep_alive;
use super::util::{ci_contains, make_upstream_socket};
use super::*;
use crate::chunked::{decode_chunked, ChunkDecoder, ChunkedError};
use crate::config;
use crate::config::{
    HttpConfig, LocationConfig, ProxyPassConfig, ProxyTimeouts, ServerConfig, UpstreamServer,
};
use crate::modules::FilterCtx;
use crate::parse::status_line::{
    parse_status_line, ParsedStatusLine, StatusLineFeed, StatusLineParser,
};
use crate::parse::{HeadersFeed, HeadersParser, HttpVersion, Method, ParsedHeader};
use crate::proxy::{self, BodyFraming};
use crate::response::{error_page, HttpResponse};
use crate::uri::normalize;
use io_uring::opcode;
use io_uring::types::Fd;
use libc::{sockaddr, sockaddr_storage, socklen_t};
use ngx_core::slab::Cookie;
use ngx_event::listener::to_sockaddr;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Proxy session phase (fine-grained inner state of ProxySession;
/// ConnState is the coarse-grained dispatch key).
#[derive(PartialEq, Eq, Clone, Copy)]
#[allow(dead_code)]
pub(super) enum ProxyPhase {
    Connecting,
    Sending,
    Receiving,
}

/// Streaming forwarding state (mirrors ngx_http_upstream's copy
/// delivery: upstream body sent to the client directly in chunks, not
/// fully buffered).
pub(super) struct ProxyStreamState {
    /// Upstream frame mode
    pub(super) framing: StreamFraming,
    /// Body bytes already forwarded (post-decode semantics — cf. the
    /// body part of r->sent)
    pub(super) sent: usize,
    /// Finishing flag (terminal block "0 CRLF" in the write buffer;
    /// write complete → finalize)
    pub(super) finishing: bool,
    pub(super) version: HttpVersion,
    pub(super) status: u16,
    /// Filtered response headers (for the finalized log entry)
    pub(super) headers: Vec<(String, String)>,
    pub(super) keep_alive: bool,
}

/// Upstream peer metadata (subset of ngx_http_upstream_t's peer
/// retry-decision inputs: carrier of u->peer.tries / cached decisions
/// — shared by the proxy_connect / DnsWait / next retry paths; cf.
/// ngx_http_upstream_test_next, line 2571).
#[derive(Clone)]
pub(super) struct PeerMeta {
    /// Named upstream group index (None = literal host — no in-group
    /// round-robin)
    pub(super) upstream_idx: Option<usize>,
    /// Peer budget (cf. u->peer.tries: group = number of servers;
    /// literal host = 1; a reused dead-connection failure of the
    /// error class bumps it by 1 on the caller side — cf.
    /// ngx_http_upstream_next's `peer.cached && ft_type ==
    /// NGX_HTTP_UPSTREAM_FT_ERROR → tries++` gate)
    pub(super) peer_tries: usize,
    /// Peer choices already consumed (initial 1 = first choice; retry
    /// allowed while attempts <= peer_tries — cf. test_next's tries > 1
    /// threshold)
    pub(super) attempts: u32,
    /// Resolved target (cf. u->peer's host form; baseline for retry
    /// reconnects)
    pub(super) target: (String, u16),
    /// Retry policy (cf. ngx_http_upstream_next_upstream decision
    /// inputs — merged product of proxy_next_upstream/_tries/_timeout)
    pub(super) retry: config::NextUpstreamPolicy,
    /// Selected in-group server index (carrier of the health flag —
    /// None = literal host / not selected)
    pub(super) server_idx: Option<usize>,
    /// First retryable-failure instant (baseline for the
    /// proxy_next_upstream_timeout budget)
    pub(super) retry_start: Option<std::time::Instant>,
    /// hash scheduling key value (cf. ngx_http_upstream_hash_module's
    /// parsed key — resolved once by start_proxy and carried through
    /// retries)
    pub(super) hash_key: Option<Vec<u8>>,
    /// Client address (ip_hash scheduling key — cf.
    /// ngx_http_upstream_ip_hash's sockaddr hash input; sticky reuse
    /// across retries)
    pub(super) remote_ip: Option<std::net::IpAddr>,
}

/// Peer health state (mirrors ngx_http_upstream_round_robin_peer's
/// fails/available — max_fails/fail_timeout health marking;
/// down_since = last failure instant (cf. peer->checked)).
#[derive(Clone, Default)]
pub(super) struct PeerHealth {
    /// Consecutive failure count within the window (cf. peer->fails)
    pub(super) fails: u32,
    /// Last failure instant (None = no failure record; cf. peer->checked)
    pub(super) down_since: Option<std::time::Instant>,
}

/// Exclusion decision (mirrors get_peer: `peer->down` always excluded;
/// `fails >= max_fails && now - checked <= fail_timeout` window
/// exclusion; window expiry restores selection — keeping fails mirrors
/// nginx semantics).
pub(super) fn peer_excluded(h: &PeerHealth, s: &UpstreamServer) -> bool {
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

pub(super) struct ProxySession {
    /// Address referenced by the Connect SQE (stable address inside
    /// the slab Arc heap object; no moves while in flight — the
    /// Connect CQE is the only exit from ProxyConnecting).
    pub(super) sockaddr: sockaddr_storage,
    pub(super) sa_len: socklen_t,
    pub(super) fd: RawFd,
    pub(super) phase: ProxyPhase,
    /// Upstream response read target — session-owned so the armed Read
    /// SQE's buffer outlives any teardown race: the server's armed_reads
    /// registry holds an Arc clone while the SQE is in flight, so a late
    /// completion (e.g. a slow backend answering after a read timeout
    /// closed the fd) copies into still-live memory instead of freed
    /// heap (cf. the close_fd shutdown-first note).
    pub(super) read_buf: Arc<[u8]>,
    /// Upstream request pending send (cf. u->request_bufs)
    pub(super) req_buf: Vec<u8>,
    pub(super) req_off: usize,
    /// Response accumulation buffer (buffered forwarding path; for the
    /// streaming path see stream_framing)
    pub(super) resp_buf: Vec<u8>,
    /// Response header parsing (starts once the status line is
    /// complete; cf. u->headers_in)
    pub(super) hdr_parser: HeadersParser,
    /// Status-line streaming validator (mirrors
    /// ngx_http_parse_status_line's byte-by-byte state machine — an
    /// illegal byte triggers 502 immediately, without waiting for a
    /// complete LF)
    pub(super) sl_parser: StatusLineParser,
    /// Number of bytes already fed to the streaming validator
    pub(super) sl_fed: usize,
    pub(super) status: Option<ParsedStatusLine>,
    /// Status-line consumed length (start of the header block)
    pub(super) status_consumed: usize,
    pub(super) headers: Vec<ParsedHeader>,
    pub(super) hdr_done: bool,
    /// Header-block end offset (including the blank line's terminator)
    pub(super) hdr_end: usize,
    /// Body framing decision (set once headers are done; mirrors
    /// ngx_http_upstream's length/chunked/connection-close decision)
    pub(super) body_expect: Option<BodyFraming>,
    /// Client request method (HEAD → no upstream body; cf. header_only)
    pub(super) method: Method,
    /// upstream keepalive pool key (Some = keepalive from group
    /// config: (host, port, capacity); mirrors
    /// ngx_http_upstream_keepalive_module's pool membership)
    pub(super) pool_key: Option<(String, u16, usize)>,
    /// Timeout triple (mirrors proxy_connect/read/send_timeout;
    /// armed per phase at each operation registration into the
    /// heartbeat deadline table — cf. the cap semantics between two
    /// adjacent operations)
    pub(super) timeouts: ProxyTimeouts,
    /// Streaming forwarding state (Some = CL-framing chunked direct
    /// delivery in progress; buffered forwarding kept as the fallback
    /// path)
    pub(super) stream: Option<ProxyStreamState>,
    /// Peer retry metadata (cf. u->peer.tries/cached — dead-connection
    /// retry decision)
    pub(super) meta: PeerMeta,
    /// Reused from the keepalive pool (cf. u->peer.cached — basis for
    /// the silent retry of a stale dead-connection failure)
    pub(super) reused: bool,
}

impl ProxySession {
    /// Close the upstream fd and reset the field to -1 (cf.
    /// ngx_close_connection). Idempotent: a second call is a no-op,
    /// so a manual close at a phase transition can never double-close
    /// a fd number later reused by another open/socket.
    pub(super) fn close_fd(&mut self) {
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

/// Upstream response header-block end search (mirrors
/// ngx_http_parse_header_line's line-scanning semantics): scan line by
/// line from `from`; on a blank line, return the header-block end
/// position (including the blank line's terminator); CRLF/LF mixed
/// variants both accepted; no complete blank line → None.
pub(super) fn find_header_end(buf: &[u8], from: usize) -> Option<usize> {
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
pub(super) struct ProxyComplete {
    pub(super) version: HttpVersion,
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

/// Result of advancing proxy parsing.
pub(super) enum ProxyParseOutcome {
    NeedMore,
    Complete(ProxyComplete),
    BadGateway,
}

/// Chunked request body advancement result (mirrors
/// ngx_http_request_body's chunked-branch terminal states:
/// complete/over-limit/malformed).
pub(super) enum ChunkedOutcome {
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

/// h2 stream task target resolution (IP literals connect directly;
/// hostnames block on resolve — deviation note: stream tasks have no
/// async DNS channel, a thread pool is left for later work).
/// ProxySession dummy (placeholder for pre-failed tasks; fd = -1 →
/// Drop does not close it).
impl ProxySession {
    pub(super) fn dummy() -> Box<ProxySession> {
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
pub(super) fn stream_frame_buf(out: &[u8], client_chunked: bool, finishing: bool) -> Vec<u8> {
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
pub(super) struct RrGroup {
    /// current_weight (signed; minus total after selection — cf. the
    /// final step of the ngx algorithm)
    pub(super) current: Vec<i64>,
    /// effective_weight (initial = weight; incremented per step while
    /// the peer's current ≤ 0, cf. the
    /// `if (peer->effective_weight < peer->weight) ++` branch)
    pub(super) effective: Vec<i64>,
    /// last: index of the most recently selected peer (next scan starts
    /// at last % n)
    pub(super) last: usize,
}

impl RrGroup {
    pub(super) fn new(servers: &[UpstreamServer]) -> Self {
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
pub(super) fn rr_pick(weights: &[u32], st: &mut RrGroup) -> usize {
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

impl HttpServer {
    // ---- proxy SQE registration ----

    /// Upstream Connect SQE (mirrors ngx_event_connect_peer).
    /// io-uring 0.7.17 Connect ABI: addr/addrlen (the port lives inside
    /// the sockaddr, cf. sockaddr_in.sin_port in network byte order).
    pub(super) fn register_proxy_connect(&mut self, cookie: Cookie) {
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
    pub(super) fn register_proxy_write(&mut self, cookie: Cookie) {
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
    pub(super) fn register_proxy_read(&mut self, cookie: Cookie) {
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

    /// Pop an idle upstream connection from the pool (mirrors the
    /// keepalive module's pool fetch).
    pub(super) fn pop_idle_conn(&mut self, host: &str, port: u16) -> Option<RawFd> {
        self.upstream_pool
            .get_mut(&(host.to_string(), port))
            .and_then(|v| v.pop())
    }

    /// Pool capacity check (mirrors the keepalive queue limit).
    pub(super) fn pool_has_room(&self, cap: usize, host: &str, port: u16) -> bool {
        self.upstream_pool
            .get(&(host.to_string(), port))
            .map(|v| v.len() < cap)
            .unwrap_or(true)
    }

    // ---- proxy state machine (cf. the ngx_http_upstream.c phase subset) ----

    /// proxy start (mirrors ngx_http_proxy_handler →
    /// proxy_create_request → the connect phase): resolve → socket →
    /// Connect SQE. resolve/socket failure → 502 (mirrors the
    /// upstream failure path).
    pub(super) fn start_proxy(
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
    pub(super) fn proxy_begin(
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

    /// connect continuation (mirrors upstream init's connect stage):
    /// socket → non-blocking → Connect SQE. Shared by the direct-IP
    /// and DNS-completed paths.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn proxy_connect(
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
    pub(super) fn h2_failover_error_allowed(retry: &config::NextUpstreamPolicy) -> bool {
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
    pub(super) fn proxy_can_retry(sess: &ProxySession, class: u32) -> bool {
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
    pub(super) fn proxy_cached_bump(reused: bool, class: u32, peer_tries: usize) -> usize {
        usize::from(reused && class == config::FT_ERROR && peer_tries == 1)
    }

    /// Retry budget check (shared by status-class retries): budget +
    /// total time + non-idempotent gate. `class` is the failure class
    /// driving the cached-connection bump (0 = none — the status-class
    /// path never bumps; cf. proxy_cached_bump).
    pub(super) fn proxy_retry_budget_ok(sess: &ProxySession, class: u32) -> bool {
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
    pub(super) fn proxy_status_retry_ok(sess: &ProxySession, status: u16) -> bool {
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
    pub(super) fn proxy_gzip_applies(&self, conn: &HttpConn, sess: &ProxySession) -> bool {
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
    pub(super) fn proxy_sub_applies(&self, conn: &HttpConn, sess: &ProxySession) -> bool {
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
    pub(super) fn proxy_mark_failure(&mut self, sess: &ProxySession) {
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
    pub(super) fn proxy_mark_success(&mut self, sess: &ProxySession) {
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
    pub(super) fn proxy_retry_next(&mut self, conn: HttpConn, sess: Box<ProxySession>, class: u32) {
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
    pub(super) fn on_proxy_connect(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn proxy_send_request(&mut self, mut conn: HttpConn) {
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
    pub(super) fn on_proxy_write(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn stream_advance(sess: &mut ProxySession, out: &mut Vec<u8>) -> Result<bool, ()> {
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

    pub(super) fn on_proxy_read(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn on_proxy_stream_write(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn proxy_parse(sess: &mut ProxySession, eof: bool) -> ProxyParseOutcome {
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
    pub(super) fn proxy_intercept_hit(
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

    pub(super) fn finish_proxy(&mut self, conn: HttpConn, pc: ProxyComplete) {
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
    pub(super) fn proxy_upstream_failed(&mut self, conn: HttpConn, status: u16) {
        self.proxy_upstream_failed_with(conn, status, &[]);
    }

    /// The intercepted/synthesized-failure variant: `www_authenticate`
    /// carries the upstream challenge values appended to the special
    /// response on a 401 intercept (cf. ngx_http_upstream_intercept_errors
    /// copying u->headers_in.www_authenticate into r->headers_out).
    pub(super) fn proxy_upstream_failed_with(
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

    /// Weighted round-robin selection (server index within the
    /// group; mirrors ngx_http_upstream_get_round_robin_peer —
    /// scheduling state advances with requests).
    pub(super) fn rr_pick(&mut self, idx: usize) -> usize {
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
    pub(super) fn rr_pick_live(&mut self, idx: usize) -> Option<usize> {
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
    pub(super) fn fnv1a(bytes: &[u8]) -> u32 {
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
    pub(super) fn hash_key_bytes(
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
    pub(super) fn pick_peer(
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
    pub(super) fn pick_among(&self, idx: usize, h: usize) -> Option<usize> {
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
    pub(super) fn least_conn_pick(&mut self, idx: usize) -> Option<usize> {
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
}

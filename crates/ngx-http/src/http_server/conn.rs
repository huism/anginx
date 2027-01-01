//! Connection state and the HTTP/1 request→response pipeline:
//! the connection state machine, read feed, response
//! finalization, the write path with its synchronous fast
//! path, and the gzip write helpers (cf. ngx_http_request.c
//! handler flow + ngx_http_write_filter_module.c).
use super::deadline::DeadlineKind;
use super::file_io::{FileSess, SYNC_FILE_MAX};
use super::request::{content_length_of, decide_keep_alive};
use super::tls::TlsSession;
use super::upstream::ChunkedOutcome;
use super::util::utf8_view;
use super::*;
use crate::chunked::{decode_chunked, decoded_upto, ChunkDecoder, ChunkedError};
use crate::h2::{H2Conn, PREFACE};
use crate::modules::{FastcgiPlan, FilterCtx, PhaseCtx, PhaseOutcome, ProxyPlan};
use crate::parse::{HttpVersion, Method, ParsedRequest, RequestFeed, RequestParser};
use crate::response::{error_page, HttpResponse};
use crate::static_mod;
use crate::uri::normalize;
use io_uring::opcode;
use io_uring::types::Fd;
use ngx_core::slab::Cookie;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Synchronous write fast-path bound: responses at or below this size
/// are attempted as a direct non-blocking socket write during the
/// commit (cf. the nginx sendfile-off handler-context writev) — a
/// fully accepted response skips its write wave entirely. Larger
/// writes and all TLS ciphertext go through the async Write SQE path.
pub(super) const SYNC_WRITE_MAX: usize = 64 * 1024;

/// Synchronous write fast-path nesting bound: pipelined requests
/// re-feed synchronously through finish_response (feed → dispatch →
/// finalize → commit_write → sync write → finish → re-feed), so an
/// unbounded pipeline would grow the stack proportionally; beyond the
/// bound the write falls back to the async Write SQE path (flat — each
/// completion arrives as a fresh CQE).
pub(super) const SYNC_WRITE_DEPTH_MAX: u32 = 16;

#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum ConnState {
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

/// Proxy session (minimal subset of `ngx_http_upstream_t`).
///
/// fd lifecycle: created by start_proxy; closed on session Drop
/// (normal-completion / error / server-stop paths all go through Drop
/// — cf. ngx_close_connection).
/// Upstream frame mode for streaming forwarding (mirrors
/// ngx_http_upstream's length/chunked/close three-state delivery).
pub(super) enum StreamFraming {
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
    pub(super) fn client_chunked(&self) -> bool {
        matches!(self, StreamFraming::Chunked(_) | StreamFraming::UntilClose)
    }
    /// Total length in Length mode
    pub(super) fn length(&self) -> Option<usize> {
        match self {
            StreamFraming::Length { total } => Some(*total),
            _ => None,
        }
    }
}

/// HTTP connection object (minimal subset of the `ngx_connection_t` +
/// `ngx_http_request_t` lifecycle).
pub(super) struct HttpConn {
    pub(super) fd: RawFd,
    pub(super) peer: SocketAddr,
    /// Pre-formatted client address string (the `$remote_addr` /
    /// LOG-phase remote address — cf. r->connection->addr_text of
    /// ngx_http_variable_remote_addr; formatted once per connection
    /// instead of once per request).
    pub(super) peer_str: String,
    /// Accepting listener index (multi-listener — default-server
    /// criterion, cf. nginx's per-addr_conf virtual-server default).
    /// Set by on_accept.
    pub(super) listener_idx: usize,
    /// keepalive idle waiting (mirrors ngx_http_keepalive's idle timer
    /// semantics: set only during the idle-wait period — cleared as
    /// soon as request activity occurs)
    pub(super) ka_idle: bool,
    /// Idle timeout duration (taken at accept time from the listener's
    /// default server effective_keepalive_timeout — deviation:
    /// Host-routed server/location-level overrides do not participate;
    /// cf. nginx's per-request loc_conf, deferred to later work)
    pub(super) ka_timeout: Duration,
    /// client_header_timeout effective duration (taken at accept time
    /// from the listener's default server effective_client_header_timeout
    /// — the same default-server criterion/deviation as ka_timeout)
    pub(super) ch_timeout: Duration,
    /// Request-wait window end (cf. the client_header_timeout
    /// ngx_add_timer: a fixed window from the arm point — accept (the
    /// first-request / TLS-handshake wait), handshake completion (the
    /// post-handshake request wait), or the first partial read of a
    /// subsequent request cycle; partial data never extends it, cf.
    /// the vendor's `!rev->timer_set` re-arm guards). None = no window
    /// (request complete / idle wait — the KaIdle deadline takes over)
    pub(super) ch_deadline: Option<Instant>,
    pub(super) state: ConnState,
    /// Resume target of a `WriteWait` (EAGAIN → POLLOUT wait): the state
    /// the connection returns to when the socket becomes writable
    /// (cf. ngx_retry_write's write-event retry — the pending operation
    /// is re-registered, never dropped)
    pub(super) write_wait_from: Option<ConnState>,
    /// Read target buffer. No-alias discipline: the state machine does
    /// not access it while the Read SQE is in flight. Task-owned Arc
    /// (same shape as ProxySession::read_buf): the armed_reads registry
    /// retains a clone while the SQE is in flight — a teardown race
    /// (the idle-close path or the h2 sweep dropping the task while
    /// the kernel still holds the buffer pointer) completes into
    /// still-live memory. On the heap: shrinks the slab Task variant
    /// size (clippy large_enum_variant).
    pub(super) read_buf: Arc<[u8]>,
    pub(super) parser: RequestParser,
    pub(super) write_buf: Vec<u8>,
    pub(super) write_off: usize,
    /// Connection disposition after the response is fully sent
    /// (serve_response decision, cf. keepalive semantics: reuse or
    /// close after writing).
    pub(super) keep_alive: bool,
    /// access log line (built by apply_response; logged after the
    /// write completes, mirroring ngx_http_log_handler's semantics of
    /// logging in the finalize phase).
    pub(super) log_line: Option<String>,
    /// Request body phase (timing of ngx_http_discard_request_body:
    /// after headers complete and before the response is sent, drain
    /// the body): Some = the parsed request is staged here and all
    /// subsequently read bytes count toward the body (discard
    /// semantics: counted, not stored; the proxy scenario stores and
    /// forwards — cf. proxy body forwarding).
    pub(super) pending_request: Option<ParsedRequest>,
    /// Remaining body bytes (0 = no body phase or completed)
    pub(super) body_left: u64,
    /// Module phase resolution product (cf. ngx_http_request_t
    /// carrying the content handler's decision result): produced by
    /// the phase engine during the request-header completion period
    /// (PREACCESS → CONTENT), consumed once the body is drained —
    /// either a proxy plan or a content response
    pub(super) pending_plan: Option<ProxyPlan>,
    /// fastcgi resolution product (consumed with the body drain — cf.
    /// pending_plan)
    pub(super) pending_fastcgi: Option<FastcgiPlan>,
    pub(super) pending_resp: Option<HttpResponse>,
    /// proxy: body store-and-forward flag (buffered forwarding; static
    /// still discards)
    pub(super) proxy_body_store: bool,
    /// proxy: body bytes already received (store-and-forward; cf. the
    /// u->request_bufs source; chunked mode: raw chunked bytes
    /// accumulate, decoded once complete)
    pub(super) body_buf: Vec<u8>,
    /// chunked request body mode (TE: chunked; mirrors
    /// ngx_http_request_body's chunked state machine — fully-buffered
    /// simplification)
    pub(super) chunked_body: bool,
    /// chunked body accumulation limit (client_max_body_size; cf.
    /// ngx_http_validate_body_size — approximated by the raw
    /// accumulated length; deviation note: nginx uses the decoded
    /// length)
    pub(super) body_limit: u64,
    /// pipelining trailing bytes (mirrors ngx_http_keepalive_handler:
    /// with batched requests in the same segment, a request's trailing
    /// bytes are kept after it completes — re-fed into the parse
    /// pipeline once the response write completes and the keepalive
    /// transition happens)
    pub(super) pipeline_buf: Vec<u8>,
    /// proxy session (Some = in the proxy phase; cf.
    /// ngx_http_request_t's upstream field)
    pub(super) proxy: Option<Box<ProxySession>>,
    /// fastcgi responder session (Some = in the fastcgi phase — cf.
    /// the proxy session field)
    pub(super) fastcgi: Option<Box<FastcgiSession>>,
    /// TLS session (Some = a listen ssl connection; cf.
    /// ngx_http_ssl_module's ssl field. After the handshake completes,
    /// the plaintext pipeline reuses the Reading/Writing states)
    pub(super) tls: Option<TlsSession>,
    /// SNI-hit server index (mirrors ngx_http_ssl_servername — the
    /// SNI-hit server becomes the connection's default virtual host;
    /// requests whose Host misses fall back to this server. None = no
    /// SNI / miss)
    pub(super) sni_server: Option<usize>,
    /// HTTP/2 connection state machine (Some = h2 mode: h2c
    /// prior-knowledge or TLS ALPN h2; mirrors ngx_http_v2_connection_t)
    pub(super) h2: Option<H2Conn>,
    /// h2c detection: first block already decided (cf. the preface
    /// validation timing)
    pub(super) h2_checked: bool,
    /// h2c preface partial accumulation (waiting for the <24-byte
    /// prefix)
    pub(super) h2_pre: Vec<u8>,
    /// Streaming file session (Some = body sent in chunks via io_uring
    /// async reads)
    pub(super) file_sess: Option<FileSess>,
    /// h2 proxy shared state (created on the first proxy request —
    /// conn/stream task coordination)
    pub(super) h2_shared: Option<Arc<Mutex<H2Shared>>>,
}

impl HttpConn {
    pub(super) fn new(fd: RawFd, peer: SocketAddr) -> Self {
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
    pub(super) fn in_body_phase(&self) -> bool {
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

/// gzip output sink (accumulates encoder output — drained after
/// [`GzStream::feed`]; the encoder's zlib state persists across
/// calls).
pub(super) struct GzSink {
    pub(super) out: Vec<u8>,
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
pub(super) struct GzStream {
    pub(super) enc: flate2::write::GzEncoder<GzSink>,
}

impl GzStream {
    pub(super) fn new(level: u32) -> std::io::Result<Self> {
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
    pub(super) fn feed(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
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
    pub(super) fn finish(&mut self) -> std::io::Result<Vec<u8>> {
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

impl HttpServer {
    pub(super) fn register_read(&mut self, cookie: Cookie) {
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

    pub(super) fn register_write(&mut self, cookie: Cookie) {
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

    pub(super) fn on_read(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn feed_read_data(&mut self, mut conn: HttpConn, data: &[u8]) {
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

    pub(super) fn on_write(&mut self, res: i32, cookie: Cookie) {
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

    // ---- chunked request body (cf. the ngx_http_request_body chunked branch) ----

    /// chunked body advance: accumulation over-limit check +
    /// full-buffer decoding (on completion body_buf is replaced by
    /// the decoded bytes — mirrors proxy_request_buffering's default
    /// -on decode-and-forward semantics).
    pub(super) fn advance_chunked(&self, conn: &mut HttpConn) -> ChunkedOutcome {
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
    pub(super) fn chunked_body_error(&mut self, conn: HttpConn, status: u16) {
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
    pub(super) fn finish_response(&mut self, mut conn: HttpConn) {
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

    /// Write-wait (POLLOUT) CQE: the socket became writable → resume
    /// the write that hit EAGAIN in its recorded state (cf. the
    /// ngx_retry_write semantics of the nginx writer — the operation is
    /// re-registered, never dropped). `res <= 0` → the connection is
    /// gone (closed/error) — the task drop runs the cleanup paths.
    pub(super) fn on_write_wait(&mut self, res: i32, cookie: Cookie) {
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

    /// POLLOUT writability wait (cf. ngx_set_write_event / EPOLLOUT):
    /// the socket buffer is full — wait until the peer drains, then the
    /// CQE handler resumes the pending write.
    pub(super) fn register_pollout(&mut self, cookie: Cookie, fd: RawFd) {
        let sqe = opcode::PollAdd::new(Fd(fd), libc::POLLOUT as u32)
            .build()
            .user_data(cookie);
        // SAFETY: PollAdd references the fd only (no buffer).
        unsafe {
            self.ring.push(sqe);
        };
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
    pub(super) fn apply_response(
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
    pub(super) fn commit_write(&mut self, mut conn: HttpConn) {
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
    pub(super) fn try_sync_write(conn: &mut HttpConn) -> bool {
        let (off, done) = Self::try_write_sync(conn.fd, &conn.write_buf);
        conn.write_off = off;
        done
    }

    /// Synchronous write loop on a non-blocking fd (cf. the nginx
    /// handler-context writev): write(2) until the buffer is fully
    /// accepted or the socket buffer fills; EINTR is retried inline.
    /// Returns (accepted_bytes, fully_written) — the caller falls back
    /// to the async Write SQE for any remainder.
    pub(super) fn try_write_sync(fd: RawFd, buf: &[u8]) -> (usize, bool) {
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
    pub(super) fn write_complete(&mut self, mut conn: HttpConn) {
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

    /// Body-fully-read dispatch (mirrors the
    /// ngx_http_read_client_request_body completion callback): proxy
    /// plan → the upstream pipeline (the stored body is the forward
    /// source); content response → response finalization. Decision
    /// products are stored into conn by the phase engine during
    /// request-header completion (mirrors ngx_http_request_t
    /// carrying the content handler's decision result).
    pub(super) fn body_complete(&mut self, mut conn: HttpConn) {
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
    pub(super) fn postprocess_response(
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
    pub(super) fn finalize_response(
        &mut self,
        conn: HttpConn,
        req: &ParsedRequest,
        resp: HttpResponse,
    ) {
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
}

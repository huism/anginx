//! h2 stream task lifecycle: spawn/ready/complete, park/window
//! machinery, SQE registration and the idle sweep (cf. src/http/v2/
//! ngx_http_v2_stream.c + the v2 request-handler stream paths).
use super::*;
use crate::chunked::ChunkDecoder;
use crate::config;
use crate::config::{FastcgiTarget, ProxyTimeouts};
use crate::fastcgi::{build_request, BuildError, HeadParser, RecordScanner};
use crate::http_server::deadline::DeadlineKind;
use crate::http_server::dns::{DnsJob, H2DnsWait};
use crate::http_server::fastcgi::FASTCGI_POOL_CAP;
use crate::http_server::upstream::{PeerMeta, ProxyPhase, ProxyStreamState};
use crate::http_server::util::{ci_contains, make_upstream_socket};
use crate::http_server::{HttpServer, Task, READ_BUF_CAP};
use crate::modules::{FastcgiPlan, LogCtx};
use crate::parse::status_line::StatusLineParser;
use crate::parse::{HeadersParser, HttpVersion, ParsedRequest};
use crate::proxy::{self, BodyFraming};
use crate::response::{error_page, HttpResponse};
use crate::uri::normalize;
use io_uring::opcode;
use io_uring::types::Fd;
use ngx_core::slab::Cookie;
use ngx_event::listener::{to_sockaddr, to_sockaddr_unix};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

impl HttpServer {
    /// Idle criterion for the h2 conn reaping (the sweep + the drain
    /// close; cf. the ngx_http_v2_handle_connection idle transition — no
    /// output queued, no active stream, nothing queued): the conn task
    /// sits in Reading with its armed read pending; the stream tasks are
    /// idle in the shared state. `draining` closes regardless of the
    /// keepalive window (cf. ngx_exiting finalizing through
    /// ngx_http_close_connection). Static-path conns (ka_idle set by
    /// finish_response) are excluded — the KaIdle deadline reaps those
    /// (one reaping mechanism per conn).
    pub(in crate::http_server) fn h2_idle_for_close(c: &HttpConn, draining: bool) -> bool {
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
    pub(in crate::http_server) fn sweep_idle_h2(&mut self) {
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
    pub(in crate::http_server) fn dispatch_h2(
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
    pub(in crate::http_server) fn spawn_h2_stream(
        &mut self,
        shared: Arc<Mutex<H2Shared>>,
        q: H2Queued,
    ) {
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
    pub(in crate::http_server) fn spawn_h2_stream_connect(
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
    pub(in crate::http_server) fn spawn_h2_fastcgi_stream(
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
    pub(in crate::http_server) fn spawn_h2_preset_fail(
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
    pub(in crate::http_server) fn spawn_h2_stream_ready(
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
    pub(in crate::http_server) fn h2_error_frames(stream_id: u32, status: u16) -> Vec<u8> {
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
    pub(in crate::http_server) fn h2_error_frames_resp(
        stream_id: u32,
        resp: &HttpResponse,
    ) -> Vec<u8> {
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
    pub(in crate::http_server) fn h2_fail(&mut self, t: &mut H2UpstreamStream, status: u16) {
        self.h2_fail_wa(t, status, &[]);
    }

    /// The intercept-aware variant: `www_authenticate` carries the
    /// upstream challenge values appended on a 401 intercept (cf.
    /// ngx_http_upstream_intercept_errors copying u->headers_in.www_authenticate
    /// into r->headers_out).
    pub(in crate::http_server) fn h2_fail_wa(
        &mut self,
        t: &mut H2UpstreamStream,
        status: u16,
        www_authenticate: &[String],
    ) {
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
    pub(in crate::http_server) fn h2_intercept_hit(
        &self,
        t: &H2UpstreamStream,
        status: u16,
    ) -> bool {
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
    pub(in crate::http_server) fn h2_init_framing(&mut self, t: &mut H2UpstreamStream) {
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
    pub(in crate::http_server) fn h2_append_data_frames(
        &mut self,
        t: &mut H2UpstreamStream,
        out: &[u8],
    ) -> bool {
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
    pub(in crate::http_server) fn h2_stream_complete(&mut self, t: H2UpstreamStream) {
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
    pub(in crate::http_server) fn on_h2_stream(&mut self, res: i32, cookie: Cookie) {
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

    // ---- h2 stream-task SQE registration (cf. the same-shape register_proxy_*;
    // sockaddr/read_buf are all stable Box-heap addresses) ----

    pub(in crate::http_server) fn register_h2_connect(&mut self, cookie: Cookie) {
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

    pub(in crate::http_server) fn register_h2_upstream_write(&mut self, cookie: Cookie) {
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

    pub(in crate::http_server) fn register_h2_upstream_read(&mut self, cookie: Cookie) {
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

    pub(in crate::http_server) fn register_h2_client_write(&mut self, cookie: Cookie) {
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
    pub(in crate::http_server) fn push_h2_client_write_sqe(&mut self, cookie: Cookie) {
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
    pub(in crate::http_server) fn h2_resume_or_park(&mut self, mut t: H2UpstreamStream) {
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
    pub(in crate::http_server) fn h2_park_window_wait(&mut self, t: H2UpstreamStream) {
        let shared = t.shared.clone();
        let mut t = t;
        t.op = H2Op::WindowWait;
        let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
        let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.win_blocked = true;
        sh.wake_cookie = Some(nc);
    }

    pub(in crate::http_server) fn h2_begin_client_write(&mut self, mut t: H2UpstreamStream) {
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
}

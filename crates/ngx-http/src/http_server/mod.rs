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

#[cfg(test)]
use crate::config::ErrorPageConfig;
use crate::config::{HttpConfig, LocationConfig, ServerConfig};
use crate::modules::{default_registry, ModuleRegistry};
use crate::uri::normalize;
use deadline::DeadlineTable;
use dns::{DnsCache, DnsJob, DnsResult, DnsWait, H2DnsWait};
use io_uring::opcode;
use io_uring::types::{Fd, Timespec};
use libc::{signalfd_siginfo, sockaddr, sockaddr_storage, socklen_t};
use ngx_core::slab::{Cookie, Slab};
use ngx_event::listener::Listener;
use ngx_event::ring::EventLoop;
use ngx_event::signal::SignalWatcher;
#[cfg(target_os = "linux")]
use rustls::ServerConnection;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::io;
use std::mem;
use std::net::{SocketAddr, ToSocketAddrs};
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tls::{build_sni_tls_config, TlsSession};
use util::{peer_addr_of, set_nodelay};

mod conn;
mod fastcgi;
mod h2;
mod upstream;

use conn::{ConnState, HttpConn, StreamFraming};
use fastcgi::{FastcgiPhase, FastcgiSession, FastcgiStreamState};
use h2::{H2Op, H2Shared, H2Up, H2UpstreamStream};
use upstream::{PeerHealth, ProxySession, RrGroup};

mod deadline;
mod dns;
mod file_io;
mod request;
mod tls;
mod util;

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

    /// Slab remove + deadline purge (mirrors ngx_del_timer at task
    /// teardown: every handler re-inserts under a fresh cookie after
    /// the remove, so purging here keeps the table bounded by live
    /// tasks instead of accumulating per-request entries).
    fn remove_task(&mut self, cookie: Cookie) -> Option<Arc<Task>> {
        self.deadlines.purge(cookie);
        self.slab.remove(cookie)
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
}

#[cfg(test)]
mod tests;

//! # TCP echo server — validation target for the io_uring event
//! # loop framework
//!
//! Mirrors the minimal closure of the nginx worker event loop
//! (`ngx_process_events_and_timers` + `ngx_event_accept` + the
//! `ngx_connection_t` read/write path):
//!
//! ```text
//! listen fd ──single-shot Accept SQE──► CQE(res=new fd)
//!     → getpeername → Connection(Reading) → Read SQE
//!     → Read CQE(res>0) → copy to write_buf → Connection(Writing) → Write SQE
//!     → Write CQE(done) → Connection(Reading) → Read SQE (keepalive loop)
//! ```
//!
//! # Key design decisions
//!
//! 1. **single-shot accept + getpeername**: each completion
//!    re-arms the next accept SQE (chained); the peer address is
//!    fetched per connection with `getpeername(fd)` — the addr
//!    buffer only serves as the SQE reference placeholder. Transient
//!    accept errors (EMFILE/ENFILE/…) defer re-arming via the
//!    heartbeat tick (backoff) instead of busy-polling or going deaf.
//! 2. **cookie semantics**: user_data holds the slab cookie directly;
//!    the operation kind is derived from `Connection.state`
//!    (Reading → this CQE completes a read, Writing → a write). The
//!    state machine guarantees at most one in-flight operation per
//!    connection at any time.
//! 3. **take-out-modify-reinsert**: on CQE handling the task is taken
//!    out of the slab (the old cookie dies via generation bump,
//!    preventing late CQEs from hitting the wrong object), modified,
//!    and re-inserted to obtain a fresh cookie.
//! 4. **no-alias discipline**: read_buf exposes a raw pointer to the
//!    SQE via `UnsafeCell`; no code touches the buffer while an
//!    operation is in flight (state-machine guarantee), and the
//!    single-threaded event loop has no concurrency.
//! 5. **heartbeat timer**: a periodic multishot Timeout (100 ms)
//!    drives the graceful-exit check for [`ServerHandle::stop`] and
//!    doubles as ring liveness probing.
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use ngx_event::echo::EchoServer;
//!
//! let mut server = EchoServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
//! let handle = server.handle();
//! // ... share `handle` with another thread, call handle.stop() ...
//! server.run().unwrap(); // returns after stop()
//! ```

use std::cell::UnsafeCell;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use io_uring::opcode;
use io_uring::types::{Fd, Timespec};
use libc::{sockaddr, sockaddr_storage, socklen_t};

use ngx_core::slab::{Cookie, Slab};

use crate::listener::{from_sockaddr, Listener};
use crate::ring::EventLoop;

/// Read buffer capacity (fixed chunk size; large payloads go through
/// multiple read/write rounds — echo semantics unchanged).
const READ_BUF_CAP: usize = 4096;

/// Heartbeat period: granularity of the stop check / ring liveness
/// probing.
const HEARTBEAT_MS: u64 = 100;

/// Backoff delay before retrying transient accept errors (cf. the
/// default 500 ms semantics of ngx_accept_mutex_delay — after
/// EMFILE/ENFILE etc., re-registration is deferred via heartbeat
/// ticks, avoiding busy-polling or going deaf when fds run out).
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Transient accept-error classification (mirrors the error branches
/// of ngx_event_accept: EAGAIN/ECONNABORTED/ENOBUFS/EINTR → retry as
/// usual; EMFILE/ENFILE → disable then retry later; any other errno
/// → fatal disable).
fn accept_transient(errno: i32) -> bool {
    matches!(
        errno,
        libc::EAGAIN
            | libc::ECONNABORTED
            | libc::ENOBUFS
            | libc::EINTR
            | libc::EMFILE
            | libc::ENFILE
    )
}

/// Slab task type.
enum Task {
    /// Accept marker (occupies a slab slot; the CQE needs no object
    /// lookup).
    Accept,
    /// Heartbeat timer marker.
    Heartbeat,
    /// Connection.
    Conn(Connection),
}

/// Address buffer referenced by the accept SQE (Box heap address is
/// stable; lives until the server is dropped).
struct AcceptCtx {
    addr: sockaddr_storage,
    len: socklen_t,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum State {
    Reading,
    Writing,
}

/// Connection object — mirrors the minimal subset of
/// `ngx_connection_t`.
struct Connection {
    fd: RawFd,
    peer: SocketAddr, // used by the HTTP layer (logging / virtual-host selection)
    state: State,
    /// Read destination buffer. No-alias discipline: nothing touches
    /// it while the Read SQE is in flight (state-machine guarantee:
    /// the connection leaves Reading only after the Read CQE is
    /// handled). Boxed on the heap: shrinks the slab Task variant
    /// size (clippy large_enum_variant).
    read_buf: Box<UnsafeCell<[u8; READ_BUF_CAP]>>,
    /// Data pending write (echo: copied from the read buffer,
    /// zero-copy chain style).
    write_buf: Vec<u8>,
    write_off: usize,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // cf. ngx_close_connection: the fd is closed when the object is destroyed
        unsafe {
            libc::close(self.fd);
        }
    }
}

// SAFETY (thread confinement): Connection (including the UnsafeCell read buffer) is only
// accessed on the event-loop thread that calls run() — once EchoServer is moved into that thread by spawn
// it is never shared across threads again (ServerHandle only holds an Arc<AtomicBool>).
// the single-threaded event-loop model has no data races, mirroring the nginx worker single-threaded model.
//
// Send: the object may be moved into the event-loop thread (spawn move).
// Sync: only to satisfy the Arc<Connection> Send bound in the slab; by discipline, references
// are never shared across threads (all access happens on the same event-loop thread).
unsafe impl Send for Connection {}
unsafe impl Sync for Connection {}

/// Cross-thread stop handle.
pub struct ServerHandle {
    stop: Arc<AtomicBool>,
}

impl ServerHandle {
    /// Request server exit (effective at the next heartbeat, delay
    /// ≤ HEARTBEAT_MS).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The echo server: listener + event loop + connection slab.
pub struct EchoServer {
    ring: EventLoop,
    slab: Slab<Task>,
    listener: Listener,
    accept_ctx: Box<AcceptCtx>,
    /// Heartbeat timespec: **must live on the heap** (Box heap
    /// address is stable). The SQE holds a *const Timespec that the
    /// kernel reads when processing the submission; a local variable
    /// would dangle, and a struct stack field's address changes after
    /// the object is moved (spawned into the event-loop thread).
    heartbeat_ts: Box<Timespec>,
    stop: Arc<AtomicBool>,
    running: bool,
    accept_cookie: Cookie,
    heartbeat_cookie: Cookie,
    /// Start instant of the accept transient-error backoff (cf. the
    /// EMFILE/ENFILE branch of ngx_event_accept — disable_accept_events
    /// with delayed retry; here re-registration is deferred via
    /// heartbeat ticks; Some = accepting paused)
    accept_backoff: Option<std::time::Instant>,
}

impl EchoServer {
    /// Bind the address and register the accept plus the
    /// heartbeat timer.
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        let listener = Listener::bind(addr)?;
        let ring = EventLoop::new()?;
        let mut slab = Slab::new();
        let accept_cookie = slab.insert(Task::Accept);
        let heartbeat_cookie = slab.insert(Task::Heartbeat);

        let mut server = EchoServer {
            ring,
            slab,
            listener,
            accept_ctx: Box::new(AcceptCtx {
                addr: unsafe { mem::zeroed() },
                len: mem::size_of::<sockaddr_storage>() as socklen_t,
            }),
            heartbeat_ts: Box::new(Duration::from_millis(HEARTBEAT_MS).into()),
            stop: Arc::new(AtomicBool::new(false)),
            running: false,
            accept_backoff: None,
            accept_cookie,
            heartbeat_cookie,
        };

        server.register_accept();
        server.register_heartbeat();
        Ok(server)
    }

    /// The actual listening address (for `:0` port scenarios).
    pub fn local_addr(&self) -> SocketAddr {
        self.listener.addr
    }

    /// Take the cross-thread stop handle.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle {
            stop: self.stop.clone(),
        }
    }

    /// Run the event loop until [`ServerHandle::stop`] (mirrors the
    /// worker main loop of `ngx_process_events_and_timers`).
    pub fn run(&mut self) -> io::Result<()> {
        self.running = true;
        while self.running {
            // two phases: poll collects CQEs (ending the mutable borrow of ring) → dispatch has full mutable access
            let events = self.ring.poll(1)?;
            for (res, ud) in events {
                self.dispatch(res, ud);
            }
        }
        Ok(())
    }

    // ---- SQE registration ----

    /// Register the accept SQE (**single-shot; on_accept
    /// re-registers after each completion**).
    ///
    /// # Why not multi-shot (important pitfall note)
    ///
    /// Kernel 6.8's `io_accept_prep` (io_uring/net.c) changed the
    /// ABI: the multishot flag moved from `sqe->accept_flags` to
    /// `sqe->ioprio`, and `accept_flags` now carries only socket
    /// flags (SOCK_CLOEXEC|SOCK_NONBLOCK). The io-uring crate 0.7.x
    /// and liburing 2.5 still write MULTISHOT into accept_flags per
    /// the old ABI → the kernel check
    /// `accept_flags & ~(SOCK_CLOEXEC|SOCK_NONBLOCK)` trips →
    /// **-EINVAL** (verified with a plain liburing C program on
    /// kernel 6.8.0-117). The single-shot layout is identical across
    /// both ABI generations — stable and reliable; the cost is one
    /// extra SQE push per connection (amortized by io_uring batch
    /// submission); revisit switching back once benchmarks show
    /// pressure and the crate adapts to multishot.
    fn register_accept(&mut self) {
        // field-level split borrow: accept_ctx (writable) / listener (read-only) / ring (writable)
        let addr_ptr = &mut self.accept_ctx.addr as *mut sockaddr_storage as *mut sockaddr;
        let len_ptr = &mut self.accept_ctx.len as *mut socklen_t;
        let fd = self.listener.fd();
        let sqe = opcode::Accept::new(Fd(fd), addr_ptr, len_ptr)
            .build()
            .user_data(self.accept_cookie);
        // SAFETY: accept_ctx is a Box heap object with a stable address that lives until the server drops;
        // for a single-shot accept the kernel holds the addr/len references until the CQE completes;
        // re-registration after completion happens on the next dispatch — timing is safe.
        // the addr content is ignored (the peer address comes from getpeername).
        assert!(
            unsafe { self.ring.push(sqe) },
            "accept SQE push 失败（SQ 满？）"
        );
    }

    fn register_heartbeat(&mut self) {
        // count=0 + MULTISHOT: infinite periodic repetition (the kernel rearms automatically)
        let sqe = crate::timer::periodic(&self.heartbeat_ts, 0, self.heartbeat_cookie);
        // SAFETY: heartbeat_ts is a Box heap object with a stable address that lives until the server drops;
        // the kernel reads the timespec while processing the SQE (after the next poll submission), when the heap block is still alive.
        unsafe {
            self.ring.push(sqe);
        }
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
        drop(task); // end the borrow, allowing the subsequent mutable borrow of self.ring
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: read_buf lives in the Connection (a slab Arc heap object with a stable address);
        // no-alias discipline: while the SQE is in flight the state machine does not touch read_buf.
        unsafe {
            self.ring.push(sqe);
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
        // SAFETY: the write_buf Vec heap buffer has a stable address; while the Writing state is in flight
        // no code modifies or reallocates write_buf (state-machine guarantee).
        unsafe {
            self.ring.push(sqe);
        }
    }

    // ---- CQE dispatch ----

    fn dispatch(&mut self, res: i32, ud: u64) {
        // check the type first (immutable borrow), then call the &mut self method (NLL ends the borrow)
        #[derive(PartialEq, Eq)]
        enum Action {
            Accept,
            Heartbeat,
            Read,
            Write,
        }
        let action = match self.slab.get(ud) {
            Some(t) => match &*t {
                Task::Accept => Action::Accept,
                Task::Heartbeat => Action::Heartbeat,
                Task::Conn(c) => match c.state {
                    State::Reading => Action::Read,
                    State::Writing => Action::Write,
                },
            },
            // stale cookie (generation mismatch): ignore — cf. nginx event debouncing
            None => return,
        };
        match action {
            Action::Accept => self.on_accept(res),
            Action::Heartbeat => self.on_heartbeat(res),
            Action::Read => self.on_read(res, ud),
            Action::Write => self.on_write(res, ud),
        }
    }

    fn on_accept(&mut self, res: i32) {
        if res < 0 {
            // accept failure (cf. the ngx_event_accept error branch,
            // ngx_event_accept.c 70-127): transient errors (EAGAIN/
            // ECONNABORTED/ENOBUFS/EINTR/EMFILE/ENFILE) → pause
            // accepts + heartbeat-tick delayed re-registration (cf. disable_accept_
            // events + the accept_mutex_delay timer — avoiding busy polling or silent death when fds run out
            // ); the rest (EINVAL/ENOTSOCK etc.) →
            // disable that listener (cf. the ngx_disable_accept_events
            // fatal branch)
            let errno = -res;
            if accept_transient(errno) {
                ngx_core::ngx_error!(
                    "accept failed (transient {}), retry deferred: {}",
                    errno,
                    res
                );
                self.accept_backoff = Some(std::time::Instant::now());
            } else {
                ngx_core::ngx_error!(
                    "accept failed (fatal {}), listener disabled: {}",
                    errno,
                    res
                );
            }
            return;
        }

        // single-shot chaining: register the next accept SQE immediately
        // (cf. nginx's ngx_event_accept re-arming the read wait right after handling)
        self.register_accept();
        let fd = res;
        let peer = match peer_addr_of(fd) {
            Ok(p) => p,
            Err(_) => {
                // getpeername failure: close directly (Drop semantics triggered manually)
                unsafe {
                    libc::close(fd);
                }
                return;
            }
        };
        set_nodelay(fd); // cf. the nginx tcp_nodelay default on

        let conn = Connection {
            fd,
            peer,
            state: State::Reading,
            read_buf: Box::new(UnsafeCell::new([0u8; READ_BUF_CAP])),
            write_buf: Vec::new(),
            write_off: 0,
        };
        ngx_core::ngx_debug!("connection accepted from {}", conn.peer);
        let cookie = self.slab.insert(Task::Conn(conn));
        self.register_read(cookie);
    }

    fn on_heartbeat(&mut self, res: i32) {
        if res < 0 {
            // heartbeat anomaly (unreachable in normal operation): log it; the server keeps running on connection CQEs
            ngx_core::ngx_error!("heartbeat timeout error: {}", res);
        }
        // accept backoff retry (cf. the delayed re-registration of ngx_add_timer(ev, accept_mutex_delay)
        // — paused accepts re-arm the SQE when the timer fires)
        if let Some(t) = self.accept_backoff {
            if t.elapsed() >= ACCEPT_RETRY_DELAY {
                self.accept_backoff = None;
                self.register_accept();
            }
        }
        if self.stop.load(Ordering::Relaxed) {
            self.running = false;
        }
        // periodic multishot: the kernel repeats automatically — no re-registration needed
    }

    fn on_read(&mut self, res: i32, cookie: Cookie) {
        // take-out-modify-reinsert: the old cookie's generation is +1, invalidating it
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            // the remaining branches are unreachable under the single-threaded discipline (a read CQE only hits Conn)
            Ok(_) | Err(_) => return,
        };

        if res > 0 {
            let n = res as usize;
            // SAFETY: the Read operation completed (CQE received) — the kernel no longer writes read_buf;
            // n <= READ_BUF_CAP (guaranteed by the SQE len).
            let data: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
            conn.write_buf = data.to_vec();
            conn.write_off = 0;
            conn.state = State::Writing;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_write(nc);
        } else if res == 0 {
            // peer close (FIN): cf. ngx_event_closed; Drop closes the fd
        } else {
            // read error: cf. ngx_connection_error; Drop closes the fd
            ngx_core::ngx_warn!("connection read error: {}", res);
        }
        // conn is dropped here (error path) or already moved into the slab (normal path)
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
                // write complete → back to Reading (the keepalive loop — cf.
                // ngx_http_keepalive_handler's connection-reuse semantics)
                conn.write_buf.clear();
                conn.write_off = 0;
                conn.state = State::Reading;
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
            } else {
                // partial write: resubmit the remainder (cf. the ngx_writev_chain loop)
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_write(nc);
            }
        } else {
            ngx_core::ngx_warn!("connection write error: {}", res);
            // Drop closes the fd
        }
    }
}

// ---- helpers ----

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    fn bind_local() -> EchoServer {
        EchoServer::bind("127.0.0.1:0".parse().unwrap()).unwrap()
    }

    /// Start the server thread; returns (join handle, stop handle,
    /// listening address).
    fn spawn(server: EchoServer) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            let mut server = server; // after the move capture, a mut binding is needed to call &mut self
            server.run().expect("server run failed");
        });
        (jh, handle, addr)
    }

    /// Accept transient-error classification (mirrors the error
    /// branches of ngx_event_accept: retry set vs fatal-disable set).
    #[test]
    fn accept_transient_classification() {
        // transient: retry as usual / delayed retry
        for e in [
            libc::EAGAIN,
            libc::ECONNABORTED,
            libc::ENOBUFS,
            libc::EINTR,
            libc::EMFILE,
            libc::ENFILE,
        ] {
            assert!(accept_transient(e), "{} 应为瞬态", e);
        }
        // fatal: disable the listener
        for e in [libc::EINVAL, libc::ENOTSOCK, libc::EBADF, libc::EIO] {
            assert!(!accept_transient(e), "{} 应为致命", e);
        }
    }

    #[test]
    fn echo_roundtrip() {
        let (jh, handle, addr) = spawn(bind_local());

        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(b"hello io_uring").unwrap();
        let mut buf = [0u8; 14];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello io_uring");

        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn echo_sequential_on_one_connection() {
        // multiple read/write rounds on one connection (keepalive-loop semantics)
        let (jh, handle, addr) = spawn(bind_local());

        let mut stream = TcpStream::connect(addr).unwrap();
        for i in 0..5 {
            let msg = format!("req-{}", i);
            stream.write_all(msg.as_bytes()).unwrap();
            let mut buf = vec![0u8; msg.len()];
            stream.read_exact(&mut buf).unwrap();
            assert_eq!(String::from_utf8(buf).unwrap(), msg);
        }

        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn echo_many_connections() {
        const N: usize = 50;
        let (jh, handle, addr) = spawn(bind_local());

        let mut streams: Vec<TcpStream> =
            (0..N).map(|_| TcpStream::connect(addr).unwrap()).collect();
        for (i, s) in streams.iter_mut().enumerate() {
            s.write_all(format!("conn-{}", i).as_bytes()).unwrap();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            let expect = format!("conn-{}", i);
            let mut buf = vec![0u8; expect.len()];
            s.read_exact(&mut buf).unwrap();
            assert_eq!(String::from_utf8(buf).unwrap(), expect);
        }

        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn echo_large_data() {
        // 256KB round-trip: READ_BUF_CAP=4096 → 64 read/write rounds;
        // concurrent client write/read (scope thread) avoids a flow-control deadlock
        let size = 256 * 1024;
        let (jh, handle, addr) = spawn(bind_local());

        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut received = vec![0u8; size];

        let mut writer = stream.try_clone().unwrap();
        std::thread::scope(|s| {
            // non-move closure: writer mutably borrowed, payload immutably borrowed;
            // the scope guarantees the child thread's lifetime; the payload stays owned outside for assertions
            s.spawn(|| {
                writer.write_all(&payload).unwrap();
            });
            stream.read_exact(&mut received).unwrap();
        });
        assert_eq!(received, payload);

        handle.stop();
        jh.join().unwrap();
    }

    #[test]
    fn echo_multiple_clients_sequential_phases() {
        // batched clients: verify slab slot reuse and generation invalidation
        let (jh, handle, addr) = spawn(bind_local());
        for batch in 0..3 {
            let mut stream = TcpStream::connect(addr).unwrap();
            let msg = format!("batch-{}", batch);
            stream.write_all(msg.as_bytes()).unwrap();
            let mut buf = vec![0u8; msg.len()];
            stream.read_exact(&mut buf).unwrap();
            assert_eq!(String::from_utf8(buf).unwrap(), msg);
            drop(stream); // trigger the peer close (the res==0 path)
        }
        handle.stop();
        jh.join().unwrap();
    }
}

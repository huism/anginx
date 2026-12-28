//! # TCP echo server — validation target for the io_uring event
//! # loop framework
//!
//! Mirrors the minimal closure of the nginx worker event loop
//! (`ngx_process_events_and_timers` + `ngx_event_accept` + the
//! `ngx_connection_t` read/write path):
//!
//! ```text
//! listen fd ──single-shot Accept SQE──► CQE(res=新fd)
//!     → getpeername → Connection(Reading) → Read SQE
//!     → Read CQE(res>0) → 拷贝到 write_buf → Connection(Writing) → Write SQE
//!     → Write CQE(完成) → Connection(Reading) → Read SQE（keepalive 循环）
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

/// 读缓冲容量（对照 nginx `NGX_MAX_STDIO` 类似的固定段大小决策；
/// 大数据由多轮 read/write 完成，echo 语义不变）。
const READ_BUF_CAP: usize = 4096;

/// 心跳周期：stop 检查粒度 / ring 活性探测。
const HEARTBEAT_MS: u64 = 100;

/// accept 瞬态错误退避重试延迟（对照 ngx_accept_mutex_delay 缺省
/// 500ms 语义——EMFILE/ENFILE 等后经心跳 tick 延迟重注册，避免
/// fd 耗尽时忙轮询或静默失聪）。
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// accept 瞬态错误判定（对照 ngx_event_accept 的错误分支：
/// EAGAIN/ECONNABORTED/ENOBUFS/EINTR → 照常重试；EMFILE/ENFILE →
/// 禁用后延迟重试；其余 errno → 致命禁用）。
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

/// slab 任务类型。
enum Task {
    /// accept 标记（占 slab 槽位，CQE 无需查对象）。
    Accept,
    /// 心跳定时器标记。
    Heartbeat,
    /// 连接。
    Conn(Connection),
}

/// accept SQE 引用的地址缓冲（Box 堆地址稳定，常驻至 server drop）。
struct AcceptCtx {
    addr: sockaddr_storage,
    len: socklen_t,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum State {
    Reading,
    Writing,
}

/// 连接对象，对照 `ngx_connection_t` 最小子集。
struct Connection {
    fd: RawFd,
    peer: SocketAddr, // HTTP 层使用（日志/虚拟主机选择）
    state: State,
    /// 读目标缓冲。no-alias 纪律：Read SQE 在途期间无人访问
    /// （状态机保证：Read CQE 处理后才离开 Reading 态）。
    /// Box 堆上：缩小 slab Task 变体体积（clippy large_enum_variant）。
    read_buf: Box<UnsafeCell<[u8; READ_BUF_CAP]>>,
    /// 待写数据（echo：从读缓冲拷贝，chain 零拷贝）。
    write_buf: Vec<u8>,
    write_off: usize,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // 对照 ngx_close_connection：fd 随对象销毁关闭
        unsafe {
            libc::close(self.fd);
        }
    }
}

// SAFETY（thread confinement）：Connection（含 UnsafeCell 读缓冲）仅在
// 调用 run() 的事件循环线程上访问——EchoServer 经 spawn 移入该线程后
// 不再跨线程共享（ServerHandle 仅持 Arc<AtomicBool>）。
// 单线程事件循环模型下无数据竞争，与 nginx worker 单线程模型同构。
//
// Send：对象可被移入事件循环线程（spawn move）。
// Sync：仅为满足 slab 中 Arc<Connection> 的 Send 约束；纪律上引用
// 永不跨线程共享（所有访问发生在同一事件循环线程内）。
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
    /// 心跳 timespec：**必须堆上**（Box 堆地址稳定）。
    /// SQE 持有 *const Timespec，内核在提交处理时读取；局部变量会悬垂，
    /// 结构体栈字段在对象 move（spawn 进事件循环线程）后地址会变。
    heartbeat_ts: Box<Timespec>,
    stop: Arc<AtomicBool>,
    running: bool,
    accept_cookie: Cookie,
    heartbeat_cookie: Cookie,
    /// accept 瞬态错误退避起点（对照 ngx_event_accept 的
    /// EMFILE/ENFILE 分支——disable_accept_events + 延迟重试；
    /// 此处经心跳 tick 延迟重注册，Some = 暂停接受中）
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
            // 两阶段：poll 收集 CQE（ring 可变借用结束）→ dispatch 全可变访问
            let events = self.ring.poll(1)?;
            for (res, ud) in events {
                self.dispatch(res, ud);
            }
        }
        Ok(())
    }

    // ---- SQE 注册 ----

    /// 注册 accept SQE（**single-shot，完成后由 on_accept 重注册**）。
    ///
    /// # 为什么不用 multi-shot（重要坑记录）
    ///
    /// 内核 6.8 的 `io_accept_prep`（io_uring/net.c）改变了 ABI：
    /// multishot 标志从 `sqe->accept_flags` 移到 `sqe->ioprio`，
    /// `accept_flags` 改为只承载 socket 标志（SOCK_CLOEXEC|SOCK_NONBLOCK）。
    /// 而 io-uring crate 0.7.x 与 liburing 2.5 仍按旧 ABI 把 MULTISHOT
    /// 写入 accept_flags → 内核校验 `accept_flags & ~(SOCK_CLOEXEC|SOCK_NONBLOCK)`
    /// 命中 → **-EINVAL**（已用纯 liburing C 程序在 kernel 6.8.0-117 实证）。
    /// single-shot 布局两代 ABI 一致，稳定可靠；代价是每连接多一次
    /// SQE push（io_uring 批量提交可摊薄）；若基准显示压力再评估
    /// crate 适配 multishot 后切回。
    fn register_accept(&mut self) {
        // 字段级拆分借用：accept_ctx(可写) / listener(只读) / ring(可写)
        let addr_ptr = &mut self.accept_ctx.addr as *mut sockaddr_storage as *mut sockaddr;
        let len_ptr = &mut self.accept_ctx.len as *mut socklen_t;
        let fd = self.listener.fd();
        let sqe = opcode::Accept::new(Fd(fd), addr_ptr, len_ptr)
            .build()
            .user_data(self.accept_cookie);
        // SAFETY: accept_ctx 为 Box 堆对象，地址稳定且存活至 server drop；
        // single-shot accept 在 CQE 完成前内核持有 addr/len 引用，
        // 完成后的重注册发生在下一次 dispatch，时序安全。
        // addr 内容被忽略（peer 地址经 getpeername 获取）。
        assert!(
            unsafe { self.ring.push(sqe) },
            "accept SQE push 失败（SQ 满？）"
        );
    }

    fn register_heartbeat(&mut self) {
        // count=0 + MULTISHOT：无限周期重复（内核自动 rearm）
        let sqe = crate::timer::periodic(&self.heartbeat_ts, 0, self.heartbeat_cookie);
        // SAFETY: heartbeat_ts 为 Box 堆对象，地址稳定且存活至 server drop；
        // 内核在 SQE 处理时（下次 poll 提交后）读取 timespec，届时堆块仍存活。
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
        drop(task); // 结束借用，允许随后可变借用 self.ring
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: read_buf 位于 Connection（slab Arc 堆对象，地址稳定）；
        // no-alias 纪律：SQE 在途期间状态机不访问 read_buf。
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
        // SAFETY: write_buf 的 Vec 堆缓冲地址稳定；Writing 态在途期间
        // 无代码修改/重分配 write_buf（状态机保证）。
        unsafe {
            self.ring.push(sqe);
        }
    }

    // ---- CQE 分发 ----

    fn dispatch(&mut self, res: i32, ud: u64) {
        // 先查类型（不可变借用），再调用 &mut self 方法（NLL 保证借用结束）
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
            // 陈旧 cookie（世代不匹配）：忽略，对照 nginx 事件去抖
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
            // accept 失败（对照 ngx_event_accept 错误分支，
            // ngx_event_accept.c 70-127）：瞬态错误（EAGAIN/
            // ECONNABORTED/ENOBUFS/EINTR/EMFILE/ENFILE）→ 暂停
            // 接受 + 心跳 tick 延迟重注册（对照 disable_accept_
            // events + accept_mutex_delay 定时器——避免 fd 耗尽
            // 时忙轮询/静默死亡）；其余（EINVAL/ENOTSOCK 等）→
            // 禁用该 listener（对照 ngx_disable_accept_events
            // 致命分支）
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

        // single-shot 链式：立即注册下一个 accept SQE
        // （对照 nginx ngx_event_accept 处理完即重新等待读事件）
        self.register_accept();
        let fd = res;
        let peer = match peer_addr_of(fd) {
            Ok(p) => p,
            Err(_) => {
                // getpeername 失败：直接关闭（Drop 语义手动触发）
                unsafe {
                    libc::close(fd);
                }
                return;
            }
        };
        set_nodelay(fd); // 对照 nginx tcp_nodelay 默认 on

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
            // 心跳异常（正常不可达）：记录；服务器仍可靠连接 CQE 运转
            ngx_core::ngx_error!("heartbeat timeout error: {}", res);
        }
        // accept 退避重试（对照 ngx_add_timer(ev, accept_mutex_delay)
        // 的延迟重注册——瞬态错误后暂停的 accept 到期重新挂 SQE）
        if let Some(t) = self.accept_backoff {
            if t.elapsed() >= ACCEPT_RETRY_DELAY {
                self.accept_backoff = None;
                self.register_accept();
            }
        }
        if self.stop.load(Ordering::Relaxed) {
            self.running = false;
        }
        // periodic multishot：内核自动重复，无需重注册
    }

    fn on_read(&mut self, res: i32, cookie: Cookie) {
        // take-out-modify-reinsert：旧 cookie 世代+1 失效
        let task = match self.slab.remove(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            // 其余分支在单线程纪律下不可达（read CQE 只命中 Conn）
            Ok(_) | Err(_) => return,
        };

        if res > 0 {
            let n = res as usize;
            // SAFETY: Read 操作已完成（收到 CQE），内核不再写 read_buf；
            // n <= READ_BUF_CAP（SQE len 保证）。
            let data: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };
            conn.write_buf = data.to_vec();
            conn.write_off = 0;
            conn.state = State::Writing;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_write(nc);
        } else if res == 0 {
            // 对端关闭（FIN）：对照 ngx_event_closed；Drop 关闭 fd
        } else {
            // 读错误：对照 ngx_connection_error；Drop 关闭 fd
            ngx_core::ngx_warn!("connection read error: {}", res);
        }
        // conn 在此 drop（错误路径）或已移入 slab（正常路径）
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
                // 写完成 → 回到 Reading（keepalive 循环，对照
                // ngx_http_keepalive_handler 的连接复用语义）
                conn.write_buf.clear();
                conn.write_off = 0;
                conn.state = State::Reading;
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
            } else {
                // 部分写：余量重提交（对照 ngx_writev_chain 循环）
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_write(nc);
            }
        } else {
            ngx_core::ngx_warn!("connection write error: {}", res);
            // Drop 关闭 fd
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

    /// 启动 server 线程，返回 (join handle, stop handle, 监听地址)。
    fn spawn(server: EchoServer) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
        let addr = server.local_addr();
        let handle = server.handle();
        let jh = std::thread::spawn(move || {
            let mut server = server; // move 捕获后需 mut 绑定以调用 &mut self
            server.run().expect("server run failed");
        });
        (jh, handle, addr)
    }

    /// accept 瞬态错误分类（对照 ngx_event_accept 错误分支：
    /// 重试集 vs 致命禁用集）。
    #[test]
    fn accept_transient_classification() {
        // 瞬态：照常重试/延迟重试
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
        // 致命：禁用 listener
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
        // 同一连接多轮读写（keepalive 循环语义）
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
        // 256KB 往返：READ_BUF_CAP=4096 → 64 轮读写；
        // 客户端写/读并发（scope 线程）避免流控死锁
        let size = 256 * 1024;
        let (jh, handle, addr) = spawn(bind_local());

        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut received = vec![0u8; size];

        let mut writer = stream.try_clone().unwrap();
        std::thread::scope(|s| {
            // 非 move 闭包：writer 可变借用、payload 不可变借用，
            // scope 保证子线程存活期；payload 归外层所有供断言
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
        // 分批客户端：验证 slab 槽位复用与世代失效机制
        let (jh, handle, addr) = spawn(bind_local());
        for batch in 0..3 {
            let mut stream = TcpStream::connect(addr).unwrap();
            let msg = format!("batch-{}", batch);
            stream.write_all(msg.as_bytes()).unwrap();
            let mut buf = vec![0u8; msg.len()];
            stream.read_exact(&mut buf).unwrap();
            assert_eq!(String::from_utf8(buf).unwrap(), msg);
            drop(stream); // 触发对端关闭（res==0 路径）
        }
        handle.stop();
        jh.join().unwrap();
    }
}

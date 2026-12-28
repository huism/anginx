//! HTTP 连接处理与服务器（仅 Linux，io_uring）。
//!
//! 对照 nginx：
//! - 请求处理驱动：`ngx_http_request.c` 的 process_request_line →
//!   process_request_headers → handler 流程（对照
//!   ngx_http_request_handler）
//! - 语义校验（Host/TE/CL/Connection）：`ngx_http_process_request_headers`
//!   各分支（对照 docs/research/nginx-http-parsing.md 第 3 节错误码表）
//! - keepalive 决策：`ngx_http_keepalive_handler` + 强制关闭状态码集
//! - worker 事件循环骨架：扩展 echo server 框架（M2）为 HTTP 管线
//!
//! # M3 简化决策（记录于 docs/PROGRESS.md）
//!
//! - 单 server/单 listener（多 server 完整匹配留 M4）
//! - 请求 body 不支持：CL>0 → 400，chunked → 501（discard body 留 M4/M5）
//! - pipelining 不支持：客户端须等响应再发下一请求（同一读分片中
//!   第二个请求的字节被丢弃；keepalive 顺序请求正常）
//! - 静态文件同步读（io_uring 异步读 M4）
//! - 信号：signalfd（SIGINT/SIGTERM/SIGQUIT → 优雅停止，对照
//!   ngx_signal_process 语义）；master/worker 进程模型留 M8

use std::cell::UnsafeCell;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use io_uring::opcode;
use io_uring::types::{Fd, Timespec};
use libc::{signalfd_siginfo, sockaddr, sockaddr_storage, socklen_t};

use ngx_core::slab::{Cookie, Slab};
use ngx_event::listener::{from_sockaddr, Listener};
use ngx_event::ring::EventLoop;
use ngx_event::signal::SignalWatcher;

use crate::config::{ErrorPageConfig, HttpConfig, ServerConfig};
use crate::parse::{
    HeaderError, HttpVersion, Method, ParseError, ParsedRequest, RequestError, RequestFeed,
    RequestParser, UriFlags,
};
use crate::response::{error_page, HttpResponse};
use crate::static_mod;
use crate::uri::{normalize, NormalizeError};

/// 读缓冲容量（对照 nginx `client_header_buffer_size`/大缓冲升级机制的
/// 单缓冲简化：8192 与 large_client_header_buffers 缺省一致）。
const READ_BUF_CAP: usize = 8192;

/// 心跳周期（stop 检查 + ring 活性探测）。
const HEARTBEAT_MS: u64 = 100;

/// M3 停止信号集（对照 ngx_signal.c：单进程即 worker 角色子集）。
const STOP_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGQUIT];

// ---- slab 任务 ----

// Conn 变体 ~384B（RequestParser 内含 Vec 组）：slab 存 Arc 堆对象，
// Task 本体不上栈热点路径；差异可接受，不再 box parser。
#[allow(clippy::large_enum_variant)]
enum Task {
    Accept,
    Heartbeat,
    Signal(SignalTask),
    Conn(HttpConn),
}

/// accept SQE 引用的地址缓冲（Box 堆地址稳定，存活至 server drop）。
struct AcceptCtx {
    addr: sockaddr_storage,
    len: socklen_t,
}

/// signalfd 读取任务（对照 ngx_signal_process 的读循环）。
struct SignalTask {
    watcher: SignalWatcher,
    /// signalfd 读缓冲。no-alias 纪律：Read SQE 在途期间不访问
    /// （on_signal 收到 CQE 后才读；重注册发生在其后）。
    info: UnsafeCell<signalfd_siginfo>,
}

// SAFETY（thread confinement）：同 echo server——对象经 spawn 移入事件
// 循环线程后不再跨线程共享；UnsafeCell 字段仅在事件循环线程访问。
unsafe impl Send for HttpConn {}
unsafe impl Sync for HttpConn {}
unsafe impl Send for SignalTask {}
unsafe impl Sync for SignalTask {}

#[derive(PartialEq, Eq, Clone, Copy)]
enum ConnState {
    Reading,
    Writing,
}

/// HTTP 连接对象（对照 `ngx_connection_t` + `ngx_http_request_t` 生命周期
/// 的最小子集）。
struct HttpConn {
    fd: RawFd,
    peer: SocketAddr,
    state: ConnState,
    /// 读目标缓冲。no-alias 纪律：Read SQE 在途期间状态机不访问。
    /// Box 堆上：缩小 slab Task 变体体积（clippy large_enum_variant）。
    read_buf: Box<UnsafeCell<[u8; READ_BUF_CAP]>>,
    parser: RequestParser,
    write_buf: Vec<u8>,
    write_off: usize,
    /// 响应发送完成后的连接去留（serve_response 决策，对照 keepalive
    /// 语义：写完后复用还是关闭）。
    keep_alive: bool,
    /// access log 行（apply_response 构造；写完成后落日志，对照
    /// ngx_http_log_handler 在 finalize 阶段记录的语义）。
    log_line: Option<String>,
    /// 请求体阶段（对照 ngx_http_discard_request_body 时机：header
    /// 完成后、响应发出前读尽 body）：Some = 已解析请求暂存于此，
    /// 后续读字节全部计入 body（M4 discard 语义：计数不存储）。
    pending_request: Option<ParsedRequest>,
    /// body 剩余字节数（0 = 无 body 阶段或已完成）
    body_left: u64,
}

impl HttpConn {
    fn new(fd: RawFd, peer: SocketAddr) -> Self {
        HttpConn {
            fd,
            peer,
            state: ConnState::Reading,
            read_buf: Box::new(UnsafeCell::new([0u8; READ_BUF_CAP])),
            parser: RequestParser::new(),
            write_buf: Vec::new(),
            write_off: 0,
            keep_alive: false,
            log_line: None,
            pending_request: None,
            body_left: 0,
        }
    }

    /// body 阶段判定（pending_request 存在且未读尽）
    fn in_body_phase(&self) -> bool {
        self.pending_request.is_some()
    }
}

impl Drop for HttpConn {
    fn drop(&mut self) {
        // 对照 ngx_close_connection：fd 随对象销毁关闭
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// 跨线程停止句柄。
pub struct ServerHandle {
    stop: Arc<AtomicBool>,
}

impl ServerHandle {
    /// 请求服务器退出（下次心跳生效，≤ HEARTBEAT_MS 延迟）。
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct HttpServer {
    ring: EventLoop,
    slab: Slab<Task>,
    listener: Listener,
    accept_ctx: Box<AcceptCtx>,
    /// 心跳 timespec：**必须堆上**（生命周期纪律，见 echo.rs）。
    heartbeat_ts: Box<Timespec>,
    config: Arc<HttpConfig>,
    stop: Arc<AtomicBool>,
    running: bool,
    accept_cookie: Cookie,
    heartbeat_cookie: Cookie,
    signal_cookie: Cookie,
    /// access log 文件（对照 ngx_http_log_module 的打开日志；
    /// None = 未配置或打开失败）。
    log_file: Option<std::fs::File>,
    /// 日志缓冲（对照 nginx buffer=4k/64k：满即写；心跳兜底 flush）。
    log_buf: Vec<u8>,
}

/// access log 缓冲阈值（对照 ngx_http_log_module 缺省 buffer 4k/64k
/// 的 4k 起步语义）。
const LOG_BUFFER_CAP: usize = 4096;

impl HttpServer {
    /// 绑定 M3 决策：使用 config 的第一个 server（单 listener）。
    /// 多 server/多 listener 留 M4。
    pub fn bind(config: Arc<HttpConfig>) -> io::Result<Self> {
        // clone 首个 server（bind_with 需 &server 且 config 移入）
        let server = config.servers[0].clone();
        Self::bind_with(config, &server)
    }

    pub fn bind_with(config: Arc<HttpConfig>, server: &ServerConfig) -> io::Result<Self> {
        let listener = Listener::bind(server.listen)?;
        let ring = EventLoop::new()?;
        let mut slab = Slab::new();
        let accept_cookie = slab.insert(Task::Accept);
        let heartbeat_cookie = slab.insert(Task::Heartbeat);

        // 信号任务：signalfd + 读缓冲（对照 ngx_signal_process 读循环）
        let watcher = SignalWatcher::new(&STOP_SIGNALS)?;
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

        let mut srv = HttpServer {
            ring,
            slab,
            listener,
            accept_ctx: Box::new(AcceptCtx {
                addr: unsafe { mem::zeroed() },
                len: mem::size_of::<sockaddr_storage>() as socklen_t,
            }),
            heartbeat_ts: Box::new(Duration::from_millis(HEARTBEAT_MS).into()),
            config,
            stop: Arc::new(AtomicBool::new(false)),
            running: false,
            accept_cookie,
            heartbeat_cookie,
            signal_cookie,
            log_file,
            log_buf: Vec::new(),
        };

        srv.register_accept();
        srv.register_heartbeat();
        srv.register_signal(srv.signal_cookie);
        Ok(srv)
    }

    /// 实际监听地址（`:0` 端口场景，集成测试使用）。
    pub fn local_addr(&self) -> SocketAddr {
        self.listener.addr
    }

    /// 取跨线程停止句柄。
    pub fn handle(&self) -> ServerHandle {
        ServerHandle {
            stop: self.stop.clone(),
        }
    }

    /// 运行事件循环直到停止（对照 `ngx_process_events_and_timers`
    /// 的 worker 主循环）。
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

    /// 缓冲满即写（对照 ngx_http_log_module 的 buffer/flush）。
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

    // ---- SQE 注册 ----

    /// 注册 accept SQE（**single-shot 链式**；kernel 6.8 ABI 坑见 echo.rs）。
    fn register_accept(&mut self) {
        let addr_ptr = &mut self.accept_ctx.addr as *mut sockaddr_storage as *mut sockaddr;
        let len_ptr = &mut self.accept_ctx.len as *mut socklen_t;
        let fd = self.listener.fd();
        let sqe = opcode::Accept::new(Fd(fd), addr_ptr, len_ptr)
            .build()
            .user_data(self.accept_cookie);
        // SAFETY: accept_ctx 为 Box 堆对象，地址稳定且存活至 server drop。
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

    /// 注册 signalfd 读取（对照 ngx_signal_process：一次读一个 siginfo）。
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

    // ---- CQE 分发 ----

    fn dispatch(&mut self, res: i32, ud: u64) {
        // 先查类型（不可变借用），再调用 &mut self 方法（NLL 保证借用结束）
        #[derive(PartialEq, Eq)]
        enum Action {
            Accept,
            Heartbeat,
            Signal,
            Read,
            Write,
        }
        let action = match self.slab.get(ud) {
            Some(t) => match &*t {
                Task::Accept => Action::Accept,
                Task::Heartbeat => Action::Heartbeat,
                Task::Signal(_) => Action::Signal,
                Task::Conn(c) => match c.state {
                    ConnState::Reading => Action::Read,
                    ConnState::Writing => Action::Write,
                },
            },
            // 陈旧 cookie（世代不匹配）：忽略
            None => return,
        };
        match action {
            Action::Accept => self.on_accept(res),
            Action::Heartbeat => self.on_heartbeat(res),
            Action::Signal => self.on_signal(res, ud),
            Action::Read => self.on_read(res, ud),
            Action::Write => self.on_write(res, ud),
        }
    }

    fn on_accept(&mut self, res: i32) {
        if res < 0 {
            // 对照 ngx_event_accept 错误分支。TODO(M9)：EMFILE 退避重试
            ngx_core::ngx_error!("accept failed: {}", res);
            return;
        }

        // single-shot 链式：立即注册下一个 accept SQE
        self.register_accept();
        let fd = res;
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

        ngx_core::ngx_debug!("http connection from {}", peer);
        let cookie = self.slab.insert(Task::Conn(HttpConn::new(fd, peer)));
        self.register_read(cookie);
    }

    fn on_heartbeat(&mut self, res: i32) {
        if res < 0 && res != -libc::ETIME {
            ngx_core::ngx_error!("heartbeat error: {}", res);
        }
        // 日志缓冲兜底 flush（对照 ngx_http_log_module 的周期 flush 语义）
        self.flush_log();
        if self.stop.load(Ordering::Relaxed) {
            self.running = false;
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
            // 对照 ngx_signal_process：QUIT/TERM/INT → 退出
            if signo == libc::SIGQUIT || signo == libc::SIGTERM || signo == libc::SIGINT {
                self.stop.store(true, Ordering::Relaxed);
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
            let n = res as usize;
            // SAFETY: Read 已完成，内核不再写 read_buf；n <= READ_BUF_CAP
            let data: &[u8] =
                unsafe { std::slice::from_raw_parts(conn.read_buf.get() as *const u8, n) };

            // body 阶段（对照 ngx_http_discard_request_body：header 完成
            // 后、响应发出前读尽 body；M4 discard 语义：计数不存储）。
            // 此阶段所有读入字节均属 body（pipelining 不支持：下一请求
            // 字节留 body 读尽后——M4 简化为丢弃超出 CL 的字节）。
            if conn.in_body_phase() {
                conn.body_left = conn.body_left.saturating_sub(n as u64);
                if conn.body_left == 0 {
                    let req = conn.pending_request.take().expect("body 阶段有暂存请求");
                    self.finish_request(conn, &req);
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
                                resp = self.apply_error_page(
                                    &self.config.error_pages,
                                    resp,
                                    req.line.version,
                                    server,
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
                    let server = self.config.find_server(host.as_deref());
                    let loc = self.config.find_location(server, &path_str);

                    // 语义校验（header 处理期 + handler 方法）
                    if let Err(mut resp) = self.validate_request(&req, server, loc) {
                        let err_pages = self.config.effective_error_pages(server, loc);
                        if !err_pages.is_empty() {
                            resp = self.apply_error_page(err_pages, resp, req.line.version, server);
                        }
                        // access log（对照 finalize：校验失败也记录）
                        let log_line = if self.config.access_log.is_some() {
                            Some(self.format_log_line(&conn, &req, &resp))
                        } else {
                            None
                        };
                        self.apply_response(conn, &resp, false, log_line);
                        return;
                    }

                    // body 阶段入口（对照 CL 校验通过后 discard 时机）：
                    // 本 chunk 剩余字节（consumed 偏移后）属 body 起始
                    if let Some(cl) = content_length_of(&req) {
                        if cl > 0 {
                            let rest = data.len().saturating_sub(consumed) as u64;
                            conn.body_left = cl.saturating_sub(rest);
                            conn.pending_request = Some(req);
                            if conn.body_left == 0 {
                                let req = conn.pending_request.take().expect("body 阶段有暂存请求");
                                self.finish_request(conn, &req);
                            } else {
                                let nc = self.slab.insert(Task::Conn(conn));
                                self.register_read(nc);
                            }
                            return;
                        }
                    }
                    self.finish_request(conn, &req);
                }
                RequestFeed::Err(e) => {
                    ngx_core::ngx_warn!("request parse error: {:?}", e);
                    let mut resp = self.parse_error_response(&e);
                    // error_page：解析失败时 location 未知 → 仅 http 级
                    // 配置生效，server 取默认（M4 简化，对照 nginx
                    // 解析错误走默认 server 主 location 的近似）
                    if !self.config.error_pages.is_empty() {
                        let server = &self.config.servers[0];
                        resp = self.apply_error_page(
                            &self.config.error_pages,
                            resp,
                            HttpVersion::HTTP_1_1,
                            server,
                        );
                    }
                    self.apply_response(conn, &resp, false, None);
                }
            }
        } else if res == 0 {
            // 对端关闭（FIN）：对照 ngx_event_closed；conn drop 关 fd
        } else {
            ngx_core::ngx_warn!("connection read error: {}", res);
        }
        // conn 在错误/drop 路径销毁；正常路径已移入 slab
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
                // 响应完整发出 → access log（对照 ngx_http_log_handler
                // 在请求 finalize 阶段记录的时机）
                if let Some(line) = conn.log_line.take() {
                    self.log_line_to_buf(&line);
                }
                // 写完成 → keepalive 决策（对照 ngx_http_keepalive_handler）
                if conn.keep_alive {
                    conn.write_buf.clear();
                    conn.write_off = 0;
                    conn.state = ConnState::Reading;
                    // keepalive 下一请求：重置解析管线
                    // （对照 ngx_http_set_keepalive：请求周期重建）
                    conn.parser = RequestParser::new();
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_read(nc);
                }
                // else: 关闭（conn drop 关 fd）
            } else {
                // 部分写：余量重提交（对照 ngx_writev_chain 循环）
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_write(nc);
            }
        } else {
            ngx_core::ngx_warn!("connection write error: {}", res);
        }
    }

    // ---- 响应管线 ----

    /// 响应写入连接（序列化 + 状态切换 + 提交写）。
    ///
    /// `body_only`：HTTP/0.9 请求——只回 body 无头（对照 nginx
    /// `r->http_version == 9` 的 header filter 行为）。
    ///
    /// take-out-modify-reinsert：conn 已在 on_read 中移出 slab（旧 cookie
    /// 失效），修改后以新 cookie 重插入。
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
        conn.write_off = 0;
        // 0.9 无 keepalive 概念（对照 nginx：0.9 响应后关闭）
        conn.keep_alive = resp.keep_alive && !body_only;
        conn.state = ConnState::Writing;
        conn.log_line = log_line;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_write(nc);
    }

    /// access log 行构造（对照 ngx_http_log_request 的 combined 布局；
    /// `$request` 由解析结果重组，0.9 无版本段）。
    fn format_log_line(&self, conn: &HttpConn, req: &ParsedRequest, resp: &HttpResponse) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let uri = String::from_utf8_lossy(&req.line.uri);
        let request = if req.line.version.is_09() {
            format!("{} {}", req.line.method.as_str(), uri)
        } else {
            format!(
                "{} {} HTTP/{}.{}",
                req.line.method.as_str(),
                uri,
                req.line.version.major,
                req.line.version.minor
            )
        };
        let referer = req
            .header("referer")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let user_agent = req
            .header("user-agent")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let remote = conn.peer.ip().to_string();
        crate::access_log::format_combined(&crate::access_log::LogFields {
            remote_addr: &remote,
            time_secs: now,
            request: &request,
            status: resp.status,
            body_bytes_sent: resp.body.len(),
            referer: referer.as_deref(),
            user_agent: user_agent.as_deref(),
        })
    }

    /// 语义校验（对照 process_request_headers 检查链；location 配置
    /// 就绪后调用——对照 nginx 请求行完成即匹配 location 的时序）。
    /// 失败 → Err(错误响应)；CL>0 合法 → Ok（进入 body 阶段）。
    ///
    /// 校验顺序对照 nginx：Host/TE/CL 在 header 处理期判定，方法支持
    /// 在 handler 分派期（static NGX_DECLINED → 405）——语义错误码
    /// 先于 405。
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
            // chunked 请求体接收留 M5（proxy 场景）
            return Err(err(501));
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
                    // 对照 clcf->client_max_body_size（M4 简化：server/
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

        // 4. 方法支持（对照 static module 只处理 GET/HEAD，其余
        //    NGX_DECLINED → core 层 405；语义校验之后才判定）
        if req.line.method != Method::Get && req.line.method != Method::Head {
            return Err(err(405));
        }

        Ok(())
    }

    /// 响应构造（对照 handler 分派 + static + error_page + HEAD；
    /// 校验通过后调用。normalize/匹配重算——与 validate_request 的
    /// 重复计算为 M4 简化，M9 优化时合并请求周期上下文）。
    fn serve_response(&self, req: &ParsedRequest) -> HttpResponse {
        let version = req.line.version;

        // keepalive 意图（对照 Connection 头 + 版本默认）
        let keep_alive = decide_keep_alive(req);

        // URI 归一化（对照 process_request_uri；%00 / .. 越界 → 400）
        let normalized = match normalize(&req.line.uri, req.line.uri_flags) {
            Ok(n) => n,
            Err(NormalizeError::NullByte) | Err(NormalizeError::DotDotOverflow) => {
                return error_page(version, 400, false)
            }
        };
        let path_str = String::from_utf8_lossy(&normalized).into_owned();

        // server/location 匹配（首 server + 最长前缀 location）
        let host = req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let server = self.config.find_server(host.as_deref());
        let loc = self.config.find_location(server, &path_str);
        let root = server.effective_root(loc);
        let index = server.effective_index(loc);

        // 静态服务（对照 ngx_http_static_handler + M4 扩展：
        // 条件请求/Range/目录跳转/autoindex 在 serve 内处理）
        let sreq = static_mod::StaticRequest {
            method: req.line.method,
            version,
            keep_alive,
            etag_enabled: server.effective_etag(loc),
            autoindex: server.effective_autoindex(loc),
            args: req.line.args.as_deref(),
            range: req.header("range"),
            if_modified_since: req.header("if-modified-since"),
            if_none_match: req.header("if-none-match"),
            if_match: req.header("if-match"),
            if_unmodified_since: req.header("if-unmodified-since"),
        };
        // try_files 预检（对照 ngx_http_try_files_module phase；M4：
        // $uri / $uri/ / =CODE / /uri fallback；@name 不支持）
        let early = match loc {
            Some(l) => l
                .try_files
                .as_ref()
                .and_then(|tf| self.try_files_precheck(tf, l, &normalized, &root, &index, &sreq)),
            None => None,
        };

        // root/alias 分派（对照 map_uri_to_path 的 root/alias 双路径）
        let mut resp = match early {
            Some(r) => r,
            None => match loc {
                Some(l) if l.alias.is_some() => {
                    let alias = l.alias.as_ref().unwrap();
                    let fs = static_mod::map_alias_path(alias, &normalized, l.prefix.len());
                    static_mod::serve_path(&fs, &normalized, &index, &sreq)
                }
                _ => static_mod::serve(&root, &index, &normalized, &sreq),
            },
        };

        // error_page 后处理（对照 ngx_http_special_response_handler：
        // 状态码命中配置 → 内部错误页/外部重定向；M4：仅一层，
        // 目标自身出错回退内置页——对照 recursive_error_pages off）
        if resp.status >= 400 {
            let err_pages = self.config.effective_error_pages(server, loc);
            if !err_pages.is_empty() {
                resp = self.apply_error_page(err_pages, resp, version, server);
            }
        }

        // gzip（对照 ngx_http_gzip_module：仅 200 + GET + 类型命中 +
        // Accept-Encoding gzip + 长度阈值；HEAD 不压缩——无 body 语义）
        if resp.status == 200
            && req.line.method == Method::Get
            && !resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("Content-Encoding"))
        {
            let gz = self.config.effective_gzip(server, loc);
            let ct = resp
                .headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("Content-Type"))
                .map(|(_, v)| v.as_str());
            if crate::gzip::should_compress(&gz, ct, resp.body.len(), req.header("accept-encoding"))
            {
                match crate::gzip::compress(&resp.body, gz.comp_level) {
                    Ok(compressed) => {
                        resp.body = compressed;
                        resp.headers
                            .push(("Content-Encoding".into(), "gzip".into()));
                        // Content-Length 由 serialize 按压缩后 body 长度
                        // 自动补（对照 gzip 链替换 content_length）
                    }
                    Err(e) => ngx_core::ngx_warn!("gzip failed: {}", e),
                }
            }
        }

        // HEAD：空 body + Content-Length = 原始大小（对照 header_only
        // 语义：长度头保留，body 不发；304 例外——无 CL/无 body）
        if req.line.method == Method::Head && resp.status != 304 {
            let len = resp.body.len();
            resp.body.clear();
            resp.headers
                .push(("Content-Length".into(), len.to_string()));
        }
        resp
    }

    /// 请求完成 → 响应 + access log + 写出（body 读尽或无 body 时）。
    fn finish_request(&mut self, conn: HttpConn, req: &ParsedRequest) {
        let body_only = req.line.version.is_09();
        let resp = self.serve_response(req);
        // access log 行（对照 ngx_http_log_handler finalize 记录）
        let log_line = if self.config.access_log.is_some() {
            Some(self.format_log_line(&conn, req, &resp))
        } else {
            None
        };
        self.apply_response(conn, &resp, body_only, log_line);
    }

    /// error_page 处理（对照 ngx_http_send_error_page）：
    /// - `/uri` 目标：内部错误页（强制 GET 语义、重匹配 location、
    ///   状态码 = overwrite 或原错误码——对照 err_status 恒覆盖）
    /// - `http(s)://` 目标：外部重定向（overwrite 为 3xx 用之，否则 302）
    /// - `@name`（命名 location）：M4 不支持 → 内置页
    fn apply_error_page(
        &self,
        err_pages: &[ErrorPageConfig],
        resp: HttpResponse,
        version: HttpVersion,
        server: &ServerConfig,
    ) -> HttpResponse {
        let ep = match err_pages.iter().find(|e| e.codes.contains(&resp.status)) {
            Some(e) => e,
            None => return resp,
        };
        let final_status = ep.overwrite.unwrap_or(resp.status);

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
                // M4 简化：错误页不带条件请求/Range 语义
                etag_enabled: false,
                autoindex: server.effective_autoindex(tloc),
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

        // @name（命名 location）或其余形式：M4 不支持 → 内置页
        ngx_core::ngx_debug!(
            "error_page target '{}' unsupported (M4, named location deferred)",
            ep.target
        );
        error_page(version, final_status, resp.keep_alive)
    }

    /// try_files 预检（对照 ngx_http_try_files_module 的循环语义）：
    /// - 非末位参数：stat 目标（`$uri` 文件测试 / `$uri/` 目录测试 /
    ///   字面 `/uri` 文件测试）；命中 → 对应响应（`$uri` 命中 →
    ///   None 走正常流程；`$uri/` 命中 → 目录处理；字面命中 →
    ///   serve_path）
    /// - 末位参数：恒不 stat——`=CODE` → 错误响应；`/uri` → 内部
    ///   重定向 fallback；`@name` M4 不支持 → warn + None
    /// - 全 miss 且末位为 stat 形式（nginx 亦 stat 末位 $uri 形式）→
    ///   None（正常流程 → 404）
    fn try_files_precheck(
        &self,
        tf: &[String],
        loc: &crate::config::LocationConfig,
        normalized: &[u8],
        root: &Path,
        index: &[String],
        sreq: &static_mod::StaticRequest,
    ) -> Option<HttpResponse> {
        // uri → fs 路径映射（root 或 alias，对照 map_uri_to_path 双路径）
        let map = |uri: &[u8]| -> Option<PathBuf> {
            match &loc.alias {
                Some(a) => Some(static_mod::map_alias_path(a, uri, loc.prefix.len())),
                None => static_mod::map_uri_to_path(root, uri),
            }
        };

        let last_idx = tf.len().saturating_sub(1);
        for (i, item) in tf.iter().enumerate() {
            let last = i == last_idx;

            // 末位参数特判（对照 handler 的 fallback 分支：恒不 stat）
            if last {
                if let Some(code) = item.strip_prefix('=') {
                    // 配置期已校验数字形式
                    let status: u16 = code.parse().unwrap_or(500);
                    return Some(error_page(sreq.version, status, sreq.keep_alive));
                }
                if item.starts_with('@') {
                    // M4：命名 location 不支持
                    ngx_core::ngx_warn!("try_files: named location '{}' unsupported (M4)", item);
                    return None;
                }
                if item.starts_with('/') {
                    return Some(self.try_files_fallback(item, root, index, sreq));
                }
                // 末位 $uri/$uri/ 形式：落入下方 stat（对照 nginx 亦 stat）
            }

            // stat 目标判定
            let (cand_uri, test_dir) = match item.as_str() {
                "$uri" => (normalized.to_vec(), false),
                "$uri/" => {
                    let mut v = normalized.to_vec();
                    // 尾斜杠已存在则不重复追加（对照 merge_slashes 语义，
                    // 避免 "//" 映射逃逸）
                    if !v.ends_with(b"/") {
                        v.push(b'/');
                    }
                    (v, true)
                }
                other => {
                    // 字面相对路径（配置期已校验形式）：尾斜杠 → 目录测试
                    let test_dir = other.ends_with('/');
                    let mut v: Vec<u8> = Vec::new();
                    if !other.starts_with('/') {
                        v.push(b'/');
                    }
                    let trimmed = if test_dir {
                        &other[..other.len() - 1]
                    } else {
                        other
                    };
                    v.extend_from_slice(trimmed.as_bytes());
                    (v, test_dir)
                }
            };

            let cand = match map(&cand_uri) {
                Some(p) => p,
                None => continue, // 映射拒绝（.. 防御）→ 视为 miss
            };
            let hit = if test_dir {
                cand.is_dir()
            } else {
                cand.is_file()
            };
            if !hit {
                continue;
            }

            // 命中：对照 handler 的 r->uri 设定 + NGX_DECLINED 后续阶段
            return match item.as_str() {
                "$uri" => None, // uri 不变 → 正常流程服务同一文件
                "$uri/" => Some(static_mod::serve_path(&cand, &cand_uri, index, sreq)),
                _ => Some(static_mod::serve_path(&cand, &cand_uri, index, sreq)),
            };
        }
        None
    }

    /// try_files 末位 `/uri` fallback：内部重定向（对照
    /// ngx_http_internal_redirect；M4 简化：当前 root 直接服务、
    /// 不重匹配 location、无 try_files 递归——对照 uri_changes
    /// 上限与 recursive 防护的近似）。
    fn try_files_fallback(
        &self,
        target: &str,
        root: &Path,
        index: &[String],
        sreq: &static_mod::StaticRequest,
    ) -> HttpResponse {
        // ?args 分割（对照 split_args；M4：静态服务不消费 args）
        let path_part = target.split('?').next().unwrap_or(target);
        let flags = UriFlags {
            complex: path_part.contains('.') || path_part.contains('#'),
            quoted: path_part.contains('%'),
            plus: path_part.contains('+'),
        };
        let normalized = match normalize(path_part.as_bytes(), flags) {
            Ok(n) => n,
            Err(_) => return error_page(sreq.version, 404, sreq.keep_alive),
        };
        static_mod::serve(root, index, &normalized, sreq)
    }

    /// 解析错误 → 状态码映射（对照 research 文档第 3 节；
    /// 解析失败时请求版本未知 → 用 1.1 呈现）。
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

/// Content-Length 数值提取（validate 通过后调用：已保证数字格式）。
fn content_length_of(req: &ParsedRequest) -> Option<u64> {
    req.header("content-length")
        .and_then(|cl| std::str::from_utf8(cl).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// keepalive 决策（对照 nginx：Connection 头显式值优先，
/// 否则 1.1 默认 keep-alive、1.0/0.9 默认 close）。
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
    use crate::config::{AccessLogConfig, LocationConfig};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};

    /// 测试根目录（每测试唯一名，避免并行测试互相干扰）。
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
            servers: vec![ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag,
                autoindex,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
            }],
            access_log,
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
        })
    }

    /// 启动 server 线程，返回 (join handle, stop handle, 监听地址)。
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

    /// 读状态行 + 头部（HEAD 响应场景：有 Content-Length 但无 body）。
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

    /// 读完整 HTTP 消息（状态行 + 头 + Content-Length body）。
    fn read_message(r: &mut BufReader<TcpStream>) -> Resp {
        let (status, headers) = read_head(r);
        let cl: usize = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0u8; cl];
        if cl > 0 {
            r.read_exact(&mut body).unwrap();
        }
        Resp {
            status,
            headers,
            body,
        }
    }

    /// 读到 EOF（HTTP/0.9 与 Connection: close 场景）。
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

        // M4：CL>0 body discard 已支持；POST → 405（方法校验，对照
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
    fn chunked_te_501() {
        let root = test_root("chunked");
        let (jh, handle, addr) = spawn(&root);

        let mut s = connect(addr);
        s.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        assert_eq!(read_message(&mut r).status, 501);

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
                format: crate::access_log::AccessLogFormat::Combined,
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

    #[test]
    fn access_log_unopenable_disabled() {
        // 日志路径不可打开（目录不存在）→ warn 并禁用，服务器照常服务
        let root = test_root("accesslog-bad");
        let config = test_config_with_log(
            &root,
            Some(AccessLogConfig {
                path: root.join("no-such-dir").join("access.log"),
                format: crate::access_log::AccessLogFormat::Combined,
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

    // ---- M4 静态增强端到端 ----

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

    // ---- M4 error_page 端到端 ----

    fn server_config_with_error_pages(
        root: &Path,
        server_level: Option<Vec<ErrorPageConfig>>,
        http_level: Vec<ErrorPageConfig>,
    ) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            servers: vec![ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: server_level,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
            }],
            access_log: None,
            error_pages: http_level,
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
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
        // 内置页含 ioring-nginx 签名（对照 special_response 格式）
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

    // ---- M4 请求体（discard）端到端 ----

    fn body_config(root: &Path, max_body: Option<u64>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            servers: vec![ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: max_body,
                gzip: crate::config::GzipOverride::default(),
            }],
            access_log: None,
            error_pages: vec![],
            client_max_body_size: max_body.unwrap_or(crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE),
            gzip: crate::gzip::GzipConfig::default(),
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

    // ---- M4 alias 端到端 ----

    #[test]
    fn alias_location_end_to_end() {
        let root = test_root("alias");
        let alias_dir = root.join("pic");
        fs::create_dir_all(&alias_dir).unwrap();
        fs::write(alias_dir.join("a.txt"), b"alias body").unwrap();
        fs::write(alias_dir.join("index.html"), b"alias index").unwrap();

        let config = Arc::new(HttpConfig {
            servers: vec![ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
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
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
            }],
            access_log: None,
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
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

    // ---- M4 try_files 端到端 ----

    fn try_files_config(root: &Path, tf: Vec<String>) -> Arc<HttpConfig> {
        Arc::new(HttpConfig {
            servers: vec![ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
                root: root.to_path_buf(),
                index: vec!["index.html".into()],
                locations: vec![LocationConfig {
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
                }],
                etag: false,
                autoindex: false,
                error_pages: None,
                client_max_body_size: None,
                gzip: crate::config::GzipOverride::default(),
            }],
            access_log: None,
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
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

    // ---- M4 gzip 端到端 ----

    #[test]
    fn gzip_end_to_end() {
        let root = test_root("gzip");
        // 200 字节可压缩内容（>= 缺省 min_length 20；text/html 命中
        // 缺省 gzip_types）
        let original: Vec<u8> = std::iter::repeat_n(b'a', 200).collect();
        fs::write(root.join("page.html"), &original).unwrap();

        let config = Arc::new(HttpConfig {
            servers: vec![ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                server_name: vec![],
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
            }],
            access_log: None,
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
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
        // Content-Length = 压缩后长度
        let cl = resp.body.len().to_string();
        assert_eq!(resp.header("Content-Length"), Some(cl.as_str()));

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
}

//! Async file streaming: dedicated file-read sessions, splice waves
//! and the synchronous file fast path (cf. the sendfile-off static
//! handler path and ngx_http_copy_filter_module.c).
use super::conn::GzStream;
use super::*;
use crate::parse::ParsedRequest;
use crate::response::HttpResponse;
use io_uring::opcode;
use io_uring::types::Fd;
use ngx_core::slab::Cookie;
use std::io;
use std::os::unix::io::RawFd;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Synchronous file fast-path bound: a streamed body at or below this
/// size is read inline during the request cycle instead of going
/// through the chunked io_uring read/write waves (cf. the nginx
/// sendfile-off static handler, which performs its file IO in the
/// handler context — one write wave per request). Larger bodies keep
/// the async streaming path so the event loop never blocks on them.
pub(super) const SYNC_FILE_MAX: u64 = 64 * 1024;

/// Streaming file chunk capacity: the dedicated read-buffer size of a
/// file session (bodies above the sync fast-path bound). Larger than
/// READ_BUF_CAP so big files cost fewer io_uring waves per request —
/// each wave is one submit_and_wait cycle; the buffer lives in
/// [`FileSess`] (heap allocation, address stable until the session
/// ends — the Read SQE target discipline).
pub(super) const FILE_READ_CAP: usize = 256 * 1024;

/// Streaming file session (mirrors ngx_http's output-filter
/// file-source send loop: read a chunk → write a chunk → read on).
pub(super) struct FileSess {
    pub(super) fd: RawFd,
    /// Current read offset (io_uring Read SQE offset)
    pub(super) offset: u64,
    /// Remaining unsent bytes
    pub(super) remaining: u64,
    /// Dedicated chunk read buffer (FILE_READ_CAP; heap allocation —
    /// the address stays stable until the session ends, the Read SQE
    /// target discipline). Separate from the client read buffer so the
    /// request-header buffer size (READ_BUF_CAP, nginx
    /// large_client_header_buffers semantics) is untouched.
    pub(super) read_buf: Box<[u8]>,
    /// Streaming gzip encoder (mirrors ngx_http_gzip_filter's chunked
    /// compression chain — constant memory; when Some, output goes
    /// through chunked framing)
    pub(super) gzip: Option<GzStream>,
    /// gzip finishing done (trailer queued after the EOF read —
    /// on_write continuation decision)
    pub(super) gz_done: bool,
    /// splice zero-copy session (mirrors ngx_sendfile's splice chain —
    /// when Some, file content goes straight to the client via kernel
    /// pipe pages, no userspace copy; mutually exclusive with the
    /// gzip/read loop)
    pub(super) splice: Option<SpliceSess>,
}

/// splice zero-copy session elements (the pipe pair).
///
/// The file offset advances via the **fd's current position**
/// (splice off_in = -1 — mirrors splice(2)'s NULL-off semantics;
/// lseek positions the start when the session is set up. Deviation
/// note: the off_in pointer form is unavailable on some kernels
/// (6.8-series measured to return 0) — the positional form is
/// portable).
pub(super) struct SpliceSess {
    /// Pipe write end (target of the file → pipe leg)
    pub(super) pipe_in: RawFd,
    /// Pipe read end (source of the pipe → client leg)
    pub(super) pipe_out: RawFd,
    /// Bytes pending in the pipe (file → pipe fill amount — the splice
    /// length of the pipe → client leg)
    pub(super) pending: u32,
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
pub(super) const SPLICE_CHUNK: u64 = 65536;

impl HttpServer {
    /// Streamed file-read CQE (mirrors the ngx_http output filter
    /// chain's read loop): res > 0 → chunk into the write pipeline;
    /// res == 0 (EOF) → finalize; < 0 → warn and close.
    pub(super) fn on_file_read(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn on_splice_file(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn on_splice_sock(&mut self, res: i32, cookie: Cookie) {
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
    pub(super) fn on_splice_wait(&mut self, res: i32, cookie: Cookie) {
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

    /// splice file → pipe SQE (mirrors splice(2)'s file_in form:
    /// single-chunk serialization — non-blocking within pipe
    /// capacity).
    pub(super) fn register_splice_file(&mut self, cookie: Cookie) {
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
    pub(super) fn register_splice_sock(&mut self, cookie: Cookie) {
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
    pub(super) fn register_splice_wait(&mut self, cookie: Cookie) {
        let fd = match self.slab.get(cookie) {
            Some(t) => match &*t {
                Task::Conn(c) => c.fd,
                _ => return,
            },
            None => return,
        };
        self.register_pollout(cookie, fd);
    }

    /// Register the file-read SQE (the io_uring form of
    /// ngx_read_file: pread semantics via the SQE offset; buffer =
    /// conn.read_buf — Box-stable address).
    pub(super) fn register_file_read(&mut self, cookie: Cookie) {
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

    /// Streamed file-send startup (mirrors the ngx_http output
    /// filter chain's file-source open + read loop): open fd →
    /// header write-out → FileReading read loop. open failure
    /// (permissions etc.) → 404 (mirrors the legacy synchronous-read
    /// failure semantics).
    pub(super) fn start_file_stream(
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
}

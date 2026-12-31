//! HTTP/2 tests: h2c/h2 framing, multiplexing, stream windows,
//! queues, priority and the h2 proxy paths.
use super::*;
use crate::config::{LocationConfig, LocationKind, ProxyPassConfig};
use crate::h2::{H2Conn, StreamPriority, PREFACE};
use crate::http_server::conn::HttpConn;
use crate::http_server::h2::{H2Backend, H2Op, H2Queued, H2Shared, H2Up, H2UpstreamStream};
use crate::http_server::upstream::ProxySession;
use crate::http_server::HttpServer;
use crate::parse::{HttpVersion, Method, ParsedRequest, RequestLine, UriFlags};
use std::fs;
use std::net::TcpStream;
use std::path::Path;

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
        let len =
            ((buf[off] as usize) << 16) | ((buf[off + 1] as usize) << 8) | buf[off + 2] as usize;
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
        let len =
            ((buf[off] as usize) << 16) | ((buf[off + 1] as usize) << 8) | buf[off + 2] as usize;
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

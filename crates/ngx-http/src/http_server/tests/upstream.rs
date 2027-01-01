//! Proxy/upstream tests: forwarding, streaming relays, retry
//! policy, round-robin/least-conn/ip-hash scheduling, peer health,
//! the connection pool and the DNS cache.
use super::*;
use crate::config::{LocationConfig, LocationKind};
use crate::http_server::conn::{ConnState, HttpConn};
use crate::http_server::dns::DnsCache;
use crate::http_server::upstream::{peer_excluded, rr_pick, PeerHealth, ProxySession, RrGroup};
use crate::http_server::{HttpServer, Task};
use ngx_event::timer::{one_shot, timespec};
use std::fs;
use std::io::{BufReader, Read};
use std::net::TcpStream;
use std::path::PathBuf;

// policy gate for h2 DNS address-level failover (cf. the ngx_http_upstream_next
// next_upstream class check): switching allowed only when the error class is on; off disables it.
#[test]
fn h2_failover_error_gate() {
    use crate::config::{NextUpstreamPolicy, FT_ERROR, FT_HTTP_502, FT_TIMEOUT};
    // default (error|timeout) → allowed
    assert!(HttpServer::h2_failover_error_allowed(
        &NextUpstreamPolicy::default()
    ));
    // off (flags 0) → forbidden
    assert!(!HttpServer::h2_failover_error_allowed(
        &NextUpstreamPolicy {
            flags: 0,
            tries: 0,
            timeout: std::time::Duration::ZERO,
        }
    ));
    // status classes only (no error bit) → forbidden (connect failure is not a status class)
    assert!(!HttpServer::h2_failover_error_allowed(
        &NextUpstreamPolicy {
            flags: FT_HTTP_502 | FT_TIMEOUT,
            tries: 0,
            timeout: std::time::Duration::ZERO,
        }
    ));
    // error only → allowed
    assert!(HttpServer::h2_failover_error_allowed(&NextUpstreamPolicy {
        flags: FT_ERROR,
        tries: 0,
        timeout: std::time::Duration::ZERO,
    }));
}

// Regression (demo /slow/ observation): the cached-connection budget
// bump is gated on the error class only (cf. ngx_http_upstream_next:
// `peer.cached && ft_type == NGX_HTTP_UPSTREAM_FT_ERROR → tries++`).
// Single-server group (peer budget 1) holding a pooled connection:
// FT_ERROR (stale-keepalive silent reconnect) gets one extra attempt;
// FT_TIMEOUT does not — nginx's single-server free branch zeroes
// tries and the bump never applies → no retry → 504 after one attempt.
#[test]
fn proxy_retry_cached_bump_error_class_only() {
    use crate::config::{FT_ERROR, FT_HTTP_502, FT_INVALID_HEADER, FT_TIMEOUT};
    let mk = |reused: bool| {
        let mut sess = ProxySession::dummy();
        sess.reused = reused;
        // single-server group: peer budget 1, first attempt consumed
        sess.meta.peer_tries = 1;
        sess.meta.attempts = 1;
        sess
    };
    // FT_ERROR on a reused connection: bump → budget 2 → retry allowed
    // (single-server cached-error: free zeroes tries, the bump restores 1)
    assert!(HttpServer::proxy_can_retry(&mk(true), FT_ERROR));
    // FT_TIMEOUT on a reused connection: no bump → budget 1 → no retry
    assert!(!HttpServer::proxy_can_retry(&mk(true), FT_TIMEOUT));
    // invalid-header class: no bump either
    assert!(!HttpServer::proxy_can_retry(&mk(true), FT_INVALID_HEADER));
    // fresh connection (not reused): no bump for any class
    assert!(!HttpServer::proxy_can_retry(&mk(false), FT_ERROR));
    assert!(!HttpServer::proxy_can_retry(&mk(false), FT_TIMEOUT));
    // multi-server group (peer budget 2): timeout retry is budgeted
    // normally (nginx counts down from N — the bump is irrelevant here)
    let mut multi = mk(true);
    multi.meta.peer_tries = 2;
    assert!(HttpServer::proxy_can_retry(&multi, FT_TIMEOUT));
    // status-class path (class 0 — never bumps): with the status flag
    // on, a single-server group still does not retry the status
    let mut sess = mk(true);
    sess.meta.retry.flags = FT_ERROR | FT_TIMEOUT | FT_HTTP_502;
    assert!(!HttpServer::proxy_status_retry_ok(&sess, 502));
    // same session, error class: the bump applies → retry allowed
    assert!(HttpServer::proxy_can_retry(&sess, FT_ERROR));
}

#[test]
fn proxy_retry_cached_bump_multi_server_never() {
    // multi-server group: the cached bump never applies (cf.
    // proxy_cached_bump — the round-robin tried mask caps attempts at
    // N distinct servers), so the error-class budget is N like any
    // other class; a single-server group keeps the bump (stale
    // reconnect)
    use crate::config::{FT_ERROR, FT_TIMEOUT};
    let mk = |peer_tries: usize, attempts: u32, reused: bool| {
        let mut sess = ProxySession::dummy();
        sess.reused = reused;
        sess.meta.peer_tries = peer_tries;
        sess.meta.attempts = attempts;
        sess
    };
    // multi (peer budget 2), reused error class: first failure retries
    // (attempts 1 < budget 2 — no bump: the budget stays 2, not 3)
    assert!(HttpServer::proxy_can_retry(&mk(2, 1, true), FT_ERROR));
    // second failure: attempts == budget → no retry (the pre-fix bump
    // allowed a third attempt that wrapped onto an already-tried peer)
    assert!(!HttpServer::proxy_can_retry(&mk(2, 2, true), FT_ERROR));
    assert!(!HttpServer::proxy_can_retry(&mk(2, 2, true), FT_TIMEOUT));
    // single (peer budget 1), reused error class: the bump still applies
    // (budget 2 → the stale reconnect is allowed once)
    assert!(HttpServer::proxy_can_retry(&mk(1, 1, true), FT_ERROR));
    // the bump helper itself: error class + single-server + reused only
    assert_eq!(HttpServer::proxy_cached_bump(true, FT_ERROR, 1), 1);
    assert_eq!(HttpServer::proxy_cached_bump(true, FT_ERROR, 2), 0);
    assert_eq!(HttpServer::proxy_cached_bump(true, FT_TIMEOUT, 1), 0);
    assert_eq!(HttpServer::proxy_cached_bump(false, FT_ERROR, 1), 0);
}

// regression test (review P2 — h2 DNS failover fd double-close):
// close_fd must reset fd to -1 after closing and be idempotent —
// otherwise Drop would close a released (possibly reused) fd number twice.
// Closure is probed through the socketpair peer (EOF on a MSG_DONTWAIT
// recv) instead of a bare-number fcntl assertion: under the parallel
// suite another test can re-open the just-released number inside the
// check window, and the bare-number probe then observes a live fd
// (cf. the h2_dead_stream hardening — the peer-side observation cannot
// be fooled by number reuse).
#[test]
fn proxy_session_close_fd_idempotent_no_double_close() {
    let mut sv = [0 as libc::c_int; 2];
    assert_eq!(
        unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        },
        0
    );
    let mut sess = ProxySession::dummy();
    sess.fd = sv[0];

    sess.close_fd();
    assert_eq!(sess.fd, -1, "close_fd 后 fd 必须复位为 -1");
    let mut probe = [0u8; 1];
    assert_eq!(
        unsafe {
            libc::recv(
                sv[1],
                probe.as_mut_ptr() as *mut libc::c_void,
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0,
        "对端应观察到 EOF——会话 fd 已关闭"
    );

    // simulate fd-number reuse: after a new open takes back the just-released
    // number, close_fd again (fd already -1) must be a no-op, never closing the new fd
    // (the new fd is owned by this test — its validity check is reuse-proof)
    use std::os::unix::io::AsRawFd;
    let reuse = std::fs::File::open("/dev/null").expect("open /dev/null");
    let reuse_fd = reuse.as_raw_fd();
    sess.close_fd();
    assert!(
        unsafe { libc::fcntl(reuse_fd, libc::F_GETFD) } >= 0,
        "二次 close_fd 不得关闭复用了同一编号的新 fd"
    );
    unsafe { libc::close(sv[1]) };
}

// same invariant on the Drop path: a session carrying a real fd has it
// closed after drop, and the internal reset guarantees no double close
// (peer-EOF probe — cf. the idempotency test's race-proof pattern).
#[test]
fn proxy_session_drop_closes_fd_once() {
    let mut sv = [0 as libc::c_int; 2];
    assert_eq!(
        unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        },
        0
    );
    {
        let mut sess = ProxySession::dummy();
        sess.fd = sv[0];
        assert_eq!(sess.fd, sv[0]);
    } // drop → close_fd
    let mut probe = [0u8; 1];
    assert_eq!(
        unsafe {
            libc::recv(
                sv[1],
                probe.as_mut_ptr() as *mut libc::c_void,
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0,
        "drop 后对端应观察到 EOF"
    );
    unsafe { libc::close(sv[1]) };
}

// Regression (worker SIGSEGV / heap corruption): tearing down an
// upstream session while its Read SQE is still armed must wake the
// read (shutdown before close). Otherwise the kernel keeps the
// blocked read alive on the orphaned socket file and — when the
// backend finally responds (e.g. ~3s after a proxy_read_timeout 504
// teardown) — copies the response into read_buf, which the HttpConn
// has already freed → heap corruption → SIGSEGV in a later malloc
// (observed via the example smoke suite: "worker failed
// (status 0xb), not respawning"). Bounded heartbeat wait: without
// the shutdown-wakeup the armed read never completes (peer stays
// open, no data) and the loop times out.
#[test]
fn proxy_session_close_fd_wakes_armed_read() {
    let mut sv = [0 as libc::c_int; 2];
    assert_eq!(
        unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        },
        0
    );
    let (a, b) = (sv[0], sv[1]);

    let mut ring = EventLoop::new().unwrap();
    let mut buf = [0u8; 16];
    // arm the read on `a` and issue it (the in-flight state at teardown)
    let sqe = opcode::Read::new(Fd(a), buf.as_mut_ptr(), buf.len() as u32)
        .build()
        .user_data(1);
    unsafe { ring.push(sqe) };
    ring.flush().unwrap();

    // teardown: close_fd must wake the armed read before closing
    let mut sess = ProxySession::dummy();
    sess.fd = a;
    sess.close_fd();

    let start = std::time::Instant::now();
    // one_shot holds a *const Timespec until processing — heap-box the
    // timespecs so their addresses stay stable across loop iterations
    let mut heartbeats: Vec<Box<Timespec>> = Vec::new();
    let mut read_res: Option<i32> = None;
    while read_res.is_none() && start.elapsed() < Duration::from_secs(3) {
        let hb = Box::new(timespec(Duration::from_millis(150)));
        unsafe { ring.push(one_shot(hb.as_ref(), 2)) };
        heartbeats.push(hb);
        for (res, ud) in ring.poll(1).unwrap() {
            if ud == 1 {
                read_res = Some(res);
            }
        }
    }
    unsafe { libc::close(b) };
    assert!(
        read_res.is_some(),
        "close_fd 必须先 shutdown 唤醒在途 read——否则 read 阻塞至对端写入（延迟拷贝 UAF 根因）"
    );
    assert!(
        read_res.unwrap() <= 0,
        "唤醒后的 read 应以无数据完成（res <= 0），实际 {}",
        read_res.unwrap()
    );
}

#[test]
fn proxy_timeout_error_page_server_level() {
    // upstream read timeout (headers never received) → the synthesized
    // 504 travels the special-response path: a server-level
    // `error_page 500 502 503 504 =500 /50x.html` intercepts it
    // (cf. ngx_http_upstream_finalize_request's `!u->header_sent` →
    // ngx_http_finalize_request → ngx_http_special_response_handler)
    let root = test_root("ep-proxy-timeout");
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

    let mut s = connect(addr);
    s.write_all(b"GET /slow HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 500, "=500 应覆盖合成 504");
    assert_eq!(resp.body, b"custom 50x page");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn proxy_real_upstream_503_passes_through() {
    // a real upstream response (headers received) passes through as-is
    // for any status — cf. `proxy_intercept_errors` defaulting off;
    // error_page intercepts only the server-synthesized statuses (the
    // streaming path already ignores status codes — the buffered path
    // is consistent now). An http-level error_page 503 must NOT rewrite
    // the backend's response.
    let root = test_root("ep-proxy-pass");
    fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
    let (backend_addr, _rx) = spawn_backend(|_| {
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 16\r\n\r\nbackend 503 body".to_vec()
    });
    let config = proxy_error_page_config(
        &root,
        backend_addr.port(),
        None,
        None,
        vec![ErrorPageConfig {
            codes: vec![503],
            overwrite: None,
            target: "/50x.html".into(),
        }],
    );
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(
        resp.status, 503,
        "上游真实 503 应透传（intercept off 默认）"
    );
    assert_eq!(resp.body, b"backend 503 body");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chunked_error_page_server_level() {
    // a chunked body error (malformed size line → 400) resolves through
    // the server-level inheritance chain — the former global-only guard
    // skipped server-level error_page configs (the doc comment always
    // claimed the inheritance)
    let root = test_root("ep-chunked");
    fs::write(root.join("400.html"), b"custom 400 page").unwrap();
    let config = server_config_with_error_pages(
        &root,
        Some(vec![ErrorPageConfig {
            codes: vec![400],
            overwrite: None,
            target: "/400.html".into(),
        }]),
        vec![],
    );
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    // GET (method validation precedes the body phase — the same
    // ordering as the 413 chunked test)
    s.write_all(
        b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nz\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 400);
    assert_eq!(resp.body, b"custom 400 page");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// proxy_intercept_errors on (cf. ngx_http_upstream_intercept_errors):
/// a real upstream 503 matching the error_page list is intercepted —
/// the backend response is discarded and the special-response path
/// serves the custom page (the default-off pass-through is covered by
/// proxy_real_upstream_503_passes_through).
#[test]
fn proxy_intercept_errors_buffered_intercepts_real_503() {
    let root = test_root("pie-buffered");
    fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
    let (ba, _rx) = spawn_backend(|_| {
        b"HTTP/1.1 503 Service Temporarily Unavailable\r\nContent-Length: 16\r\n\r\nbackend 503 body"
            .to_vec()
    });
    let mut cfg = proxy_error_page_config(
        &root,
        ba.port(),
        None,
        Some(vec![ErrorPageConfig {
            codes: vec![503],
            overwrite: Some(500),
            target: "/50x.html".into(),
        }]),
        vec![],
    );
    Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
    let (jh, handle, addr) = spawn_config(cfg);

    let mut s = connect(addr);
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 500, "intercept + =500 overwrite should apply");
    assert_eq!(
        resp.body, b"custom 50x page",
        "intercepted response should serve the custom page"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// proxy_intercept_errors on the streaming path: the intercept
/// decision runs before the body is relayed (cf.
/// ngx_http_upstream_process_header: test_next → intercept_errors →
/// process_headers). A 503 with CL > READ_BUF_CAP starts streaming —
/// the backend body must never reach the client.
#[test]
fn proxy_intercept_errors_streaming_intercepts_real_503() {
    let root = test_root("pie-stream");
    fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
    let (ba, _rx) = spawn_backend(|_| {
        b"HTTP/1.1 503 Service Temporarily Unavailable\r\nContent-Length: 16384\r\n\r\n".to_vec()
    });
    let mut cfg = proxy_error_page_config(
        &root,
        ba.port(),
        None,
        Some(vec![ErrorPageConfig {
            codes: vec![503],
            overwrite: Some(500),
            target: "/50x.html".into(),
        }]),
        vec![],
    );
    Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
    let (jh, handle, addr) = spawn_config(cfg);

    let mut s = connect(addr);
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(
        resp.status, 500,
        "streaming intercept should apply before relay"
    );
    assert_eq!(
        resp.body, b"custom 50x page",
        "the backend body must never reach the client"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// proxy_intercept_errors over h2c: the stream takes the special-
/// response path (h2_fail) for the intercepted upstream status —
/// the client sees the overwrite status + the custom page frames.
#[test]
fn proxy_intercept_errors_h2_intercepts_real_503() {
    let root = test_root("pie-h2");
    fs::write(root.join("50x.html"), b"custom 50x page").unwrap();
    let (ba, _rx) = spawn_backend(|_| {
        b"HTTP/1.1 503 Service Temporarily Unavailable\r\nContent-Length: 16\r\n\r\nbackend 503 body"
            .to_vec()
    });
    let mut cfg = proxy_error_page_config(
        &root,
        ba.port(),
        None,
        Some(vec![ErrorPageConfig {
            codes: vec![503],
            overwrite: Some(500),
            target: "/50x.html".into(),
        }]),
        vec![],
    );
    Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
    let (jh, handle, addr) = spawn_config(cfg);

    let url = format!("http://{}/x", addr);
    let out = std::process::Command::new("curl")
        .args(["-s", "--max-time", "10", "--http2-prior-knowledge", "-i"])
        .arg(&url)
        .output()
        .expect("curl unavailable");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("HTTP/2 500"),
        "h2 intercept should apply: {:?}",
        text
    );
    assert!(
        text.contains("custom 50x page"),
        "h2 intercept body mismatch: {:?}",
        text
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A 401 intercept carries the upstream WWW-Authenticate challenge
/// (cf. ngx_http_upstream_intercept_errors copying
/// u->headers_in.www_authenticate into r->headers_out).
#[test]
fn proxy_intercept_errors_401_carries_www_authenticate() {
    let root = test_root("pie-401");
    let (ba, _rx) = spawn_backend(|_| {
        b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"demo\"\r\nContent-Length: 0\r\n\r\n"
            .to_vec()
    });
    let mut cfg = proxy_error_page_config(
        &root,
        ba.port(),
        None,
        Some(vec![ErrorPageConfig {
            codes: vec![401],
            overwrite: None,
            target: String::new(),
        }]),
        vec![],
    );
    Arc::get_mut(&mut cfg).unwrap().servers[0].proxy_intercept_errors = Some(true);
    let (jh, handle, addr) = spawn_config(cfg);

    let mut s = connect(addr);
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 401, "401 intercept keeps the original status");
    assert_eq!(
        resp.header("WWW-Authenticate"),
        Some("Basic realm=\"demo\""),
        "the upstream challenge should ride along"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// h1 proxy streaming under socket-buffer pressure — the same
/// mechanism as the h2 test on the ProxyStreaming write path: the
/// client holds its read side while the relay pushes the body into
/// the socket, then drains (Connection: close ends the exchange at
/// EOF). A write that gives up on EAGAIN leaves the body short.
#[test]
fn h1_proxy_stream_completes_under_socket_pressure() {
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
    s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    // hold the read side: the relay pushes the body into the socket
    // buffer untouched — the write side must absorb the pressure
    std::thread::sleep(Duration::from_millis(500));
    let buf = drain_to(&s, Duration::from_millis(1500), Duration::from_secs(20));
    handle.stop();
    jh.join().unwrap();
    let sep = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("h1 压力测试：响应头应完整到达");
    let head = String::from_utf8_lossy(&buf[..sep]).into_owned();
    let body = &buf[sep + 4..];
    assert!(head.contains("200"), "h1 压力测试：状态应为 200: {}", head);
    assert_eq!(
        body.len(),
        BODY,
        "h1 压力测试：body 应完整（写被丢弃则短收）"
    );
    assert_eq!(body, &big[..], "h1 压力测试：body 内容不一致");
}

/// `proxy_config` with an http-level `sub_filter` pair (for the
/// replacement-vs-streaming gate tests).
fn proxy_config_sub(
    server_pp: Option<crate::config::ProxyPassConfig>,
    locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
    sub: (String, String),
) -> Arc<HttpConfig> {
    proxy_config_inner(
        Some(crate::config::SubFilterOverride {
            subs: Some(vec![sub]),
            ..Default::default()
        }),
        Vec::new(),
        server_pp,
        locs,
    )
}

#[test]
fn proxy_get_forwards_and_returns() {
    let (backend_addr, backend_rx) = spawn_backend(|req| {
        assert!(req.starts_with(b"GET /hello.txt HTTP/1.1\r\n"), "{:?}", req);
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\n\r\nproxied".to_vec()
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
    // framing: CL (not TE)
    assert_eq!(resp.header("Content-Length"), Some("7"));
    assert_eq!(resp.header("Transfer-Encoding"), None);

    // request received upstream: $proxy_host (non-default port → host:port)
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
    // variable template expansion (cf. the ngx_http_script proxy_pass compiled-segment
    // evaluation): $uri/$request_method/$host/$http_*/$scheme/
    // $remote_addr all forms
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
            Some("/p$uri?m=$request_method&h=$host&u=$http_user_agent&s=$scheme&r=$remote_addr"),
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
fn proxy_pass_variable_uri_location_tail_not_appended() {
    // cf. the ngx_http_proxy_create_request variables branch: with
    // variables in the proxy_pass template the evaluated URI is used
    // verbatim — the location tail is not appended (a query-carrying
    // template also drops the original args). The demo /var-uri/ shape:
    // query-carrying template + matched location prefix — the tail must
    // not leak into the last query parameter value
    let (backend_addr, backend_rx) = spawn_backend(|req| {
        let s = String::from_utf8_lossy(req).into_owned();
        assert!(
            s.starts_with("GET /api/echo?u=/var-uri/x&tag=demo HTTP/1.1\r\n"),
            "{}",
            s
        );
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
    });
    let cfg = proxy_config(
        None,
        vec![(
            "/var-uri/".to_string(),
            Some(pp(
                "127.0.0.1",
                backend_addr.port(),
                Some("/api/echo?u=$uri&tag=demo"),
            )),
        )],
    );
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    s.write_all(b"GET /var-uri/x HTTP/1.1\r\nHost: t\r\n\r\n")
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
    // template without ? passes the original args through — an
    // intentional deviation: nginx's variables branch
    // (ngx_http_proxy_create_request) uses the evaluated URI verbatim
    // and drops the original args; anginx keeps the passthrough (a URI
    // containing ? still truncates the args, cf. the documented
    // proxy_pass semantics)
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
    // client headers: Host replaced with $proxy_host; Connection not passed through;
    // normal headers forwarded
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
    // Host replacement
    assert!(
        fwd.contains(&format!("Host: 127.0.0.1:{}\r\n", backend_addr.port())),
        "{}",
        fwd
    );
    assert!(!fwd.contains("client.example"));
    // normal headers forwarded (lowercase casing deviation)
    assert!(fwd.contains("x-custom: v\r\n"), "{}", fwd);
    // Connection: the client's not passed through; the proxy layer rebuilds close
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
    // chunked decode → CL re-framing
    assert_eq!(resp.body, b"hello world");
    assert_eq!(resp.header("Content-Length"), Some("11"));
    assert_eq!(resp.header("Transfer-Encoding"), None);
    handle.stop();
    jh.join().unwrap();
}

#[test]
fn proxy_until_close_body() {
    let (backend_addr, _rx) =
        spawn_backend(|_| b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nbody-until-close".to_vec());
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
    // upstream replies a CL header but no body for HEAD (cf. header_only)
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
    // CL passed through (cf. nginx: HEAD responses keep the upstream CL); no body
    assert!(headers
        .iter()
        .any(|(n, v)| n.eq_ignore_ascii_case("content-length") && v == "5"));
    let _ = backend_rx.recv().unwrap();
    handle.stop();
    jh.join().unwrap();
}

#[test]
fn proxy_502_on_connect_refused() {
    // take-then-release port → connect refused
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
            // illegal prefix, no LF, keep connection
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
    // location /api/ + proxy_pass http://…/ → prefix replacement
    // (cf. ngx_http_proxy_create_request: plcf->uri + uri[loc_len..])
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
    // server-level proxy_pass, location unconfigured → inheritance applies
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

/// Status-class retry on the streaming path (cf.
/// ngx_http_upstream_process_header's test_next at header-parse
/// completion): a 502 whose body spans multiple reads
/// (Content-Length > READ_BUF_CAP) starts streaming — the retry
/// decision must still fire before the body reaches the client.
/// Group [A: streamed 502, B: small 200] with the http_502 class
/// enabled → the client gets B's 200.
#[test]
fn proxy_streamed_status_retry() {
    let (ba, _rx_a) = spawn_backend(|_| {
        let mut v = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 16384\r\n\r\n".to_vec();
        // body > READ_BUF_CAP (8192) → headers + partial body in the
        // first read batch → the streaming (NeedMore/eligible) path
        v.extend(std::iter::repeat_n(b'x', 16384));
        v
    });
    let (bb, bb_rx) = spawn_backend(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
    let grp = crate::config::UpstreamConfig {
        name: "grp".into(),
        servers: vec![
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: ba.port(),
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
            },
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: bb.port(),
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
            },
        ],
        keepalive: 0,
        algorithm: Default::default(),
    };
    let mut cfg = proxy_config_up(
        vec![grp],
        None,
        vec![("/".to_string(), Some(pp("grp", 0, None)))],
    );
    // enable the http_502 status class (the http-level default is
    // error|timeout — nginx's proxy_next_upstream default)
    Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_502;
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(
        resp.status, 200,
        "流式 502 应在响应体送达客户端前重试到下一后端"
    );
    assert_eq!(resp.body, b"ok");
    // the retried request reached backend B
    let fwd = bb_rx.recv().unwrap();
    assert!(fwd.starts_with(b"GET /a HTTP/1.1\r\n"), "{:?}", fwd);
    handle.stop();
    jh.join().unwrap();
}

/// Streaming-relay partial-write resubmission must keep the upstream
/// session alive: dropping it in the partial branch would close the
/// upstream fd mid-stream and leave the next write CQE panicking on
/// the session expect (worker crash — the root cause behind the
/// load-dependent `proxy_streamed_large_response` flake).
#[test]
fn proxy_stream_write_partial_keeps_session() {
    let mut server = HttpServer::bind(proxy_config(None, vec![])).unwrap();
    let mut sv = [0 as libc::c_int; 2];
    assert_eq!(
        unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        },
        0
    );
    let (up_fd, cl_fd) = (sv[0], sv[1]);
    let mut sess = ProxySession::dummy();
    sess.fd = up_fd; // a live upstream fd — the partial branch must not close it
    let mut conn = HttpConn::new(cl_fd, "127.0.0.1:1".parse().unwrap());
    conn.state = ConnState::ProxyStreaming;
    conn.proxy = Some(sess);
    conn.write_buf = vec![0u8; 100];
    let cookie = server.slab.insert(Task::Conn(conn));
    // partial completion: 40 of 100 bytes sent → resubmit the remainder
    server.on_proxy_stream_write(40, cookie);
    assert!(
        unsafe { libc::fcntl(up_fd, libc::F_GETFD) } >= 0,
        "部分写重提交不得关闭上游 fd（会话丢失 → 下一次写 CQE panic）"
    );
}

/// Status-class health accounting (cf. ngx_http_upstream_next's free
/// state): a retried 5xx frees the peer with NGX_PEER_FAILED — it
/// counts toward max_fails and the exclusion window skips it on the
/// follow-up request. Group [A: 502, B: 200] + http_502.
#[test]
fn proxy_status_retry_5xx_counts_toward_max_fails() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits_a = Arc::new(AtomicUsize::new(0));
    let ha = Arc::clone(&hits_a);
    let ba = spawn_backend_n(
        move |_| {
            ha.fetch_add(1, Ordering::SeqCst);
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 2\r\n\r\nno".to_vec()
        },
        2,
    );
    let bb = spawn_backend_n(
        |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        2,
    );
    let grp = crate::config::UpstreamConfig {
        name: "grp".into(),
        servers: vec![
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: ba.port(),
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
            },
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: bb.port(),
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
            },
        ],
        keepalive: 0,
        algorithm: Default::default(),
    };
    let mut cfg = proxy_config_up(
        vec![grp],
        None,
        vec![("/".to_string(), Some(pp("grp", 0, None)))],
    );
    Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_502;
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    let mut r = BufReader::new(s.try_clone().unwrap());
    // request 1: A's 502 retried to B → the client gets B's 200
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"ok");
    // request 2: A excluded (fails 1 >= max_fails 1 within the window) →
    // B directly; the pre-fix success-marking left A selectable and the
    // rotation reached it again
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    assert_eq!(
        hits_a.load(Ordering::SeqCst),
        1,
        "5xx 重试应计入 max_fails（A 被窗口剔除，不再被选）"
    );
    handle.stop();
    jh.join().unwrap();
}

/// 403/404 retries free the peer with NGX_PEER_NEXT — the else branch
/// keeps the failure count at zero: A stays selectable and the strict
/// alternation reaches it again on the follow-up request.
#[test]
fn proxy_status_retry_403_404_not_counted() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits_a = Arc::new(AtomicUsize::new(0));
    let ha = Arc::clone(&hits_a);
    let ba = spawn_backend_n(
        move |_| {
            ha.fetch_add(1, Ordering::SeqCst);
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\n\r\n404".to_vec()
        },
        2,
    );
    let bb = spawn_backend_n(
        |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        2,
    );
    let grp = crate::config::UpstreamConfig {
        name: "grp".into(),
        servers: vec![
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: ba.port(),
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
            },
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: bb.port(),
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
            },
        ],
        keepalive: 0,
        algorithm: Default::default(),
    };
    let mut cfg = proxy_config_up(
        vec![grp],
        None,
        vec![("/".to_string(), Some(pp("grp", 0, None)))],
    );
    Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_404;
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    let mut r = BufReader::new(s.try_clone().unwrap());
    for _ in 0..2 {
        s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
    }
    assert_eq!(
        hits_a.load(Ordering::SeqCst),
        2,
        "404 重试不应计入失败（A 保持可选，轮询再次到达）"
    );
    handle.stop();
    jh.join().unwrap();
}

/// mark_success conditional reset (cf. the free_round_robin else
/// branch `if (peer->accessed < peer->checked) peer->fails = 0`): the
/// reset applies on a post-expiry re-selection; a within-window
/// success (selectable because fails < max_fails) keeps the
/// accumulated fails.
#[test]
fn proxy_mark_success_conditional_reset() {
    let grp = crate::config::UpstreamConfig {
        name: "grp".into(),
        servers: vec![
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: 1,
                weight: 1,
                max_fails: 2,
                fail_timeout: std::time::Duration::from_secs(1),
                down: false,
            },
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: 2,
                weight: 1,
                max_fails: 2,
                fail_timeout: std::time::Duration::from_secs(1),
                down: false,
            },
        ],
        keepalive: 0,
        algorithm: Default::default(),
    };
    let mut server = HttpServer::bind(proxy_config_up(vec![grp], None, vec![])).unwrap();
    let mut sess = ProxySession::dummy();
    sess.meta.upstream_idx = Some(0);
    sess.meta.server_idx = Some(0);
    // within-window success: the accumulated fails stay
    server.peer_health[0][0].fails = 1;
    server.peer_health[0][0].down_since = Some(std::time::Instant::now());
    server.proxy_mark_success(&sess);
    assert_eq!(
        server.peer_health[0][0].fails, 1,
        "窗口内成功不应清零 fails（对照 accessed == checked）"
    );
    // post-expiry re-selection success: the reset applies
    server.peer_health[0][0].fails = 1;
    server.peer_health[0][0].down_since = Some(
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(2))
            .expect("系统运行时间应大于 2 秒"),
    );
    server.proxy_mark_success(&sess);
    assert_eq!(
        server.peer_health[0][0].fails, 0,
        "窗口过期后的成功应清零 fails（对照 accessed < checked）"
    );
}

/// Connection failures count even when no retry follows (cf.
/// ngx_http_upstream_next: free(NGX_PEER_FAILED) runs before the
/// budget/flag checks): with `proxy_next_upstream off` the connect
/// failure to A still marks it — the third request skips A (the
/// pre-fix gate-internal marking left it selectable).
#[test]
fn proxy_connect_failure_counts_with_retry_off() {
    // unreachable port (bind then discard — connection refused)
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let alive = spawn_backend_n(
        |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        2,
    );
    let grp = crate::config::UpstreamConfig {
        name: "grp".into(),
        servers: vec![
            crate::config::UpstreamServer {
                host: "127.0.0.1".into(),
                port: dead,
                weight: 1,
                max_fails: 1,
                fail_timeout: std::time::Duration::from_secs(10),
                down: false,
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
    };
    let mut cfg = proxy_config_up(
        vec![grp],
        None,
        vec![("/".to_string(), Some(pp("grp", 0, None)))],
    );
    // proxy_next_upstream off — retries disabled, failures still count
    Arc::get_mut(&mut cfg).unwrap().next_upstream = 0;
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    let mut r = BufReader::new(s.try_clone().unwrap());
    // request 1: A refused → off → no retry → 502 (A counts the failure)
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 502);
    // request 2: A excluded → B → 200
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    // request 3: A still excluded → B → 200 (the pre-fix code reached A
    // again by alternation → 502)
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp3 = read_message(&mut r);
    assert_eq!(resp3.status, 200, "off 时连接失败仍应计入 max_fails");
    handle.stop();
    jh.join().unwrap();
}

/// 429 status-class retry (cf. the ngx_http_upstream_next_errors
/// `{429}` entry): with the http_429 flag the retried 429 counts
/// toward max_fails like any other non-403/404 class (the free
/// state is NGX_PEER_FAILED)
#[test]
fn proxy_status_retry_429_counts_toward_max_fails() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits_a = Arc::new(AtomicUsize::new(0));
    let ha = Arc::clone(&hits_a);
    let ba = spawn_backend_n(
        move |_| {
            ha.fetch_add(1, Ordering::SeqCst);
            b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 3\r\n\r\n429".to_vec()
        },
        2,
    );
    let bb = spawn_backend_n(
        |_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        2,
    );
    let grp = |port_a: u16, port_b: u16| crate::config::UpstreamConfig {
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
        algorithm: Default::default(),
    };
    let mut cfg = proxy_config_up(
        vec![grp(ba.port(), bb.port())],
        None,
        vec![("/".to_string(), Some(pp("grp", 0, None)))],
    );
    Arc::get_mut(&mut cfg).unwrap().next_upstream |= crate::config::FT_HTTP_429;
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    let mut r = BufReader::new(s.try_clone().unwrap());
    // request 1: A's 429 retried to B → the client gets B's 200
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"ok");
    // request 2: A excluded (the retried 429 counted) → B directly
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    assert_eq!(
        hits_a.load(Ordering::SeqCst),
        1,
        "429 重试应计入 max_fails（A 被窗口剔除）"
    );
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
    // missing → None
    assert!(c.pick("nope").is_none());
    // multi-address rotation
    c.insert("h.example", vec![a1, a2], None);
    let (s1, n1) = c.pick("h.example").expect("命中");
    let (s2, _n2) = c.pick("h.example").expect("命中");
    let (s3, _n3) = c.pick("h.example").expect("命中");
    assert_eq!(n1, 2, "地址数 = peer_tries 预算");
    assert_ne!(s1, s2, "轮询应交替");
    assert_eq!(s3, s1, "第三拍回到首地址（模轮转）");
    // single address → always the same
    let mut c2 = DnsCache::new();
    c2.insert("one", vec![a1], None);
    assert_eq!(c2.pick("one").unwrap().0, a1);
    assert_eq!(c2.pick("one").unwrap().0, a1);
    // TTL expired → cleared (None) — per-entry TTL (valid=/response TTL)
    let mut expired = DnsCache::new();
    expired.insert("x", vec![a1], Some(std::time::Duration::ZERO));
    assert!(expired.pick("x").is_none(), "TTL 0 → 立即过期");
    // empty list not cached
    let mut c3 = DnsCache::new();
    c3.insert("empty", vec![], None);
    assert!(c3.pick("empty").is_none());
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
    // no failure record → selected
    assert!(!peer_excluded(&PeerHealth::default(), &srv));
    // fails < max_fails → selected
    let h = PeerHealth {
        fails: 1,
        down_since: Some(std::time::Instant::now()),
    };
    assert!(!peer_excluded(&h, &srv));
    // fails >= max_fails and within the window → excluded
    let h = PeerHealth {
        fails: 2,
        down_since: Some(std::time::Instant::now()),
    };
    assert!(peer_excluded(&h, &srv));
    // window expired (checked earlier than fail_timeout) → restored
    let old = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(20))
        .unwrap();
    let h = PeerHealth {
        fails: 2,
        down_since: Some(old),
    };
    assert!(!peer_excluded(&h, &srv));
    // down flag always excluded (even without failures)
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
    // two backends answer with distinguishable bytes ('A'/'B') — sticky → three requests same byte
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
    // known vector: FNV-1a 32("a") = 0xE40C292C (well-known test vector)
    assert_eq!(HttpServer::fnv1a(b"a"), 0xE40C292C);
}

/// upstream down-flag exclusion (mirrors get_peer's peer->down
/// branch): group [A down, B alive] → all requests reach B; A's
/// port being unreachable is also never selected.
#[test]
fn upstream_down_flag_excluded() {
    // unreachable port (bind then discard — connection refused)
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
            fastcgi: Default::default(),
            server_name: vec![],
            default_server: false,
            root: PathBuf::from("/nonexistent-proxy-test"),
            index: vec!["index.html".into()],
            locations: vec![LocationConfig {
                concat: Default::default(),
                sub_filter: Default::default(),
                kind: LocationKind::Prefix,
                fastcgi: Default::default(),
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
        upstreams: vec![crate::config::UpstreamConfig {
            name: "grp".into(),
            servers: vec![
                crate::config::UpstreamServer {
                    host: "127.0.0.1".into(),
                    port: dead,
                    weight: 1,
                    max_fails: 1,
                    fail_timeout: std::time::Duration::from_secs(10),
                    down: true, // always excluded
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
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = TcpStream::connect(addr).unwrap();
    // both requests reach live B (down A never selected — no retry delay)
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
    // two-connection backend (spawn_backend is one-shot accept — literal hosts have
    // no upstream pool; each request opens a new upstream connection; the thread exit closes the listener)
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
    // request 1 (first resolution: async job → cache → rotation/failover)
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200, "localhost 解析应可达（含 ::1 失败切换）");
    assert_eq!(resp1.body, b"ok");
    // request 2 (cache-hit direct path)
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
    // 100KiB upstream chunked response in 16 chunks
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

/// An active sub_filter forces the buffered path on a
/// streaming-eligible proxy response (the relay bypasses the
/// response-filter chain that performs the replacement): the
/// substitution applies to the whole body.
#[test]
fn proxy_streamed_sub_filter_buffered() {
    // 200k body of 'a' — over READ_BUF_CAP the upstream body spans
    // multiple reads (the streaming-eligible shape)
    let big: Vec<u8> = std::iter::repeat_n(b'a', 200_000).collect();
    let big2 = big.clone();
    let (backend_addr, _rx) = spawn_backend(move |_req| {
        let mut v = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
            big2.len()
        )
        .into_bytes();
        v.extend_from_slice(&big2);
        v
    });
    let cfg = proxy_config_sub(
        None,
        vec![(
            "/".to_string(),
            Some(pp("127.0.0.1", backend_addr.port(), None)),
        )],
        // sub ("aaa" → "b"): once → the body shortens by 2
        ("aaa".to_string(), "b".to_string()),
    );
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    s.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.body.len(),
        200_000 - 2,
        "替换后体长应为 199998（aaa→b 缩短 2）"
    );
    assert_eq!(&resp.body[..1], b"b", "替换应已应用（首处 aaa → b）");
    assert!(
        resp.body[1..].iter().all(|&b| b == b'a'),
        "其余字节应保持原样（once 语义）"
    );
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
    // equal weight → strict alternation (keeping the original modulo rotation behavior)
    let w2 = [1u32, 1];
    let mut st = RrGroup::new(&[srv(1), srv(1)]);
    let seq: Vec<usize> = (0..6).map(|_| rr_pick(&w2, &mut st)).collect();
    assert_eq!(seq, vec![0, 1, 0, 1, 0, 1]);

    // weight 2:1 → A takes 2 within 3 cycles (nginx weighted round-robin distribution)
    let w21 = [2u32, 1];
    let mut st = RrGroup::new(&[srv(2), srv(1)]);
    let picks: Vec<usize> = (0..12).map(|_| rr_pick(&w21, &mut st)).collect();
    let a = picks.iter().filter(|&&i| i == 0).count();
    let b = picks.iter().filter(|&&i| i == 1).count();
    assert_eq!((a, b), (8, 4), "picks: {:?}", picks);

    // three servers 1:1:2 → shares proportional to weights
    let w = [1u32, 1, 2];
    let mut st = RrGroup::new(&[srv(1), srv(1), srv(2)]);
    let picks: Vec<usize> = (0..40).map(|_| rr_pick(&w, &mut st)).collect();
    let c = [0, 1, 2].map(|k| picks.iter().filter(|&&i| i == k).count());
    assert_eq!(c, [10, 10, 20], "counts: {:?}", c);
}

#[test]
fn proxy_upstream_round_robin() {
    // two-backend group (equal-weight weighted round-robin = alternation): request 1 → A, request 2 → B;
    // same-connection keepalive reuse check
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

    // request 1 → servers[0] (A)
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"A");
    // request 2 → servers[1] (B) — same-connection keepalive
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.body, b"B");

    // Host header = upstream group name (cf. set_vars(&url): URL host as-is)
    let fwd_a = String::from_utf8_lossy(&rx_a.recv().unwrap()).into_owned();
    assert!(fwd_a.contains("Host: grp\r\n"), "期望组名 Host: {}", fwd_a);
    let _ = rx_b.recv().unwrap();

    handle.stop();
    jh.join().unwrap();
}

#[test]
fn proxy_read_timeout_504() {
    // slow backend response (1.5s) + read timeout 200ms → 504 (cf.
    // proxy_read_timeout → NGX_HTTP_GATEWAY_TIME_OUT)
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
            fastcgi: Default::default(),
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
    // upstream keepalive: two client requests (same connection) reuse the same upstream connection
    // (count=1 backend: without reuse the second request gets no response)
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

    // request 1 (new upstream connection)
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"ok");
    // request 2 (reuses the pooled upstream connection)
    s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.body, b"ok");

    // the same upstream connection receives two requests
    let m1 = String::from_utf8_lossy(&backend_rx.recv().unwrap()).into_owned();
    let m2 = String::from_utf8_lossy(&backend_rx.recv().unwrap()).into_owned();
    assert!(m1.starts_with("GET /a HTTP/1.1\r\n"), "{}", m1);
    assert!(m2.starts_with("GET /b HTTP/1.1\r\n"), "{}", m2);
    // keepalive request headers (cf. the keepalive configuration shape)
    assert!(m1.contains("Connection: keep-alive\r\n"), "{}", m1);
    assert!(m2.contains("Connection: keep-alive\r\n"), "{}", m2);
    // Host = group name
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
        // connection 1: answered → closed immediately (backend-side FIN — the pooled connection goes stale)
        let (mut s, _) = listener.accept().unwrap();
        let _ = read_upstream_request_opt(&mut s);
        let _ = s.write_all(&resp);
        let _ = s.flush();
        drop(s);
        let _ = closed_tx.send(None);
        // connection 2 (retry, new connection): answered normally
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

    // request 1 (new upstream connection) → normal
    s.write_all(b"GET /a HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"ok");
    // wait for the backend to close connection 1 (the pooled fd becomes a stale dead connection)
    closed_rx.recv().unwrap();
    // request 2: reusing the dead connection fails → retry with a new connection (cf. the stale race)
    s.write_all(b"GET /b HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200, "死连接应静默重试而非 502");
    assert_eq!(resp2.body, b"ok");
    // the retry connection receives the replayed request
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
        // first server: accepts then closes immediately (request headers never reach EOF)
        let (s, _) = dead_l.accept().unwrap();
        drop(s);
    });
    std::thread::spawn(move || {
        // second server: answers normally + signal that the request arrived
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

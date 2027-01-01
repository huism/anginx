//! FastCGI tests: protocol relay, params, streaming, pooling and
//! the h2c fastcgi paths.
use super::*;
use crate::config::ProxyTimeouts;
use crate::fastcgi::{HeadParser, RecordScanner};
use crate::h2::PREFACE;
use crate::http_server::conn::{ConnState, HttpConn, StreamFraming};
use crate::http_server::fastcgi::{FastcgiPhase, FastcgiSession, FastcgiStreamState};
use crate::http_server::{HttpServer, Task, READ_BUF_CAP};
use crate::parse::HttpVersion;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

/// Read one FastCGI request opening from a stream (records until
/// the empty STDIN terminator). Returns `Ok(false)` on EOF (the
/// peer closed the connection).
fn read_fastcgi_request(stream: &mut TcpStream) -> std::io::Result<bool> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 65536];
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(false); // EOF — the peer closed
        }
        buf.extend_from_slice(&tmp[..n]);
        // consume complete records; the empty STDIN terminates the request
        loop {
            if buf.len() < 8 {
                break;
            }
            let rtype = buf[1];
            let len = ((buf[4] as usize) << 8) | buf[5] as usize;
            let pad = buf[6] as usize;
            if buf.len() < 8 + len + pad {
                break;
            }
            buf.drain(..8 + len + pad);
            if rtype == crate::fastcgi::FCGI_STDIN && len == 0 {
                return Ok(true);
            }
        }
    }
}

/// Spawn a keep-alive-aware fake responder (cf. php-fpm under
/// FCGI_KEEP_CONN): accepts connections in a loop — counting each —
/// and, per connection, serves successive FastCGI requests until
/// the peer closes. The counters let a test assert whether anginx
/// reused one pooled connection or opened a fresh one per request.
/// `stop` (set by the test) ends the accept loop.
fn spawn_keepalive_fpm(
    response: Vec<u8>,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // non-blocking accept: the loop polls the stop flag between
    // accepts (TcpListener has no accept timeout in std)
    listener.set_nonblocking(true).unwrap();
    let conns = Arc::new(AtomicUsize::new(0));
    let reqs = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (c2, r2, s2) = (conns.clone(), reqs.clone(), stop.clone());
    let h = std::thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        continue;
                    }
                    break; // listener closed / real error
                }
            };
            c2.fetch_add(1, Ordering::Relaxed);
            // accept may inherit the listener's non-blocking flag —
            // force a blocking stream with a read timeout so the serve
            // loop waits for the next request (and notices EOF when
            // anginx closes the connection)
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            // serve successive requests on this connection until the
            // peer closes (EOF) — keeping it open between requests is
            // exactly what FCGI_KEEP_CONN asks of the responder
            loop {
                match read_fastcgi_request(&mut stream) {
                    Ok(true) => {
                        r2.fetch_add(1, Ordering::Relaxed);
                        if stream.write_all(&response).is_err() {
                            break;
                        }
                        let _ = stream.flush();
                    }
                    Ok(false) => break, // EOF
                    Err(_) => break,
                }
            }
        }
    });
    (addr, conns, reqs, stop, h)
}

/// Fastcgi test server config (server-level pass + params; the
/// handler claims every request — registry order: fastcgi before
/// static). `gzip_on` enables the http-level gzip for the filter-
/// chain scenario.
fn fcgi_config(
    target: String,
    root: PathBuf,
    params: Vec<(String, String)>,
    gzip_on: bool,
) -> Arc<HttpConfig> {
    fcgi_config_inner(target, root, params, gzip_on, None, None, None)
}

/// `fcgi_config` with a server-level split regex (for
/// `fastcgi_split_path_info` tests).
fn fcgi_config_split(
    target: String,
    root: PathBuf,
    params: Vec<(String, String)>,
    split_pat: &str,
) -> Arc<HttpConfig> {
    let rx = crate::config::CompiledRegex::new(split_pat, false).unwrap();
    fcgi_config_inner(target, root, params, false, Some(rx), None, None)
}

/// `fcgi_config` with `fastcgi_keep_conn` set (for the connection
/// reuse tests).
fn fcgi_config_keep_conn(
    target: String,
    root: PathBuf,
    params: Vec<(String, String)>,
    keep_conn: bool,
) -> Arc<HttpConfig> {
    fcgi_config_inner(target, root, params, false, None, Some(keep_conn), None)
}

/// `fcgi_config` with an http-level `sub_filter` pair (for the
/// replacement-vs-streaming gate tests).
fn fcgi_config_sub(
    target: String,
    root: PathBuf,
    params: Vec<(String, String)>,
    sub: (String, String),
) -> Arc<HttpConfig> {
    fcgi_config_inner(
        target,
        root,
        params,
        false,
        None,
        None,
        Some(crate::config::SubFilterOverride {
            subs: Some(vec![sub]),
            ..Default::default()
        }),
    )
}

#[test]
fn fastcgi_get_basic_and_params() {
    let root = test_root("fcgi-basic");
    let body = b"<html>hello from php</html>";
    let resp = canned(
        "HTTP/1.1 200 OK",
        &[
            "Content-Type: text/html",
            &format!("Content-Length: {}", body.len()),
        ],
        body,
    );
    // the fake responder's address is needed in the config up front
    let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(
        faddr.to_string(),
        root.to_path_buf(),
        vec![("FFASTCGI".to_string(), "demo".to_string())],
        false,
    );
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /index.php?a=1&b=2 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(mr.body, body);
    let h = |name: &str| {
        mr.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(h("content-type").as_deref(), Some("text/html"));
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    let cap = capture.lock().unwrap().clone().expect("responder 捕获");
    let p = |name: &str| {
        cap.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(p("REQUEST_METHOD").as_deref(), Some("GET"));
    assert_eq!(p("SCRIPT_NAME").as_deref(), Some("/index.php"));
    assert_eq!(
        p("SCRIPT_FILENAME").as_deref(),
        Some(root.join("index.php").to_str().unwrap())
    );
    assert_eq!(p("DOCUMENT_ROOT").as_deref(), Some(root.to_str().unwrap()));
    assert_eq!(p("QUERY_STRING").as_deref(), Some("a=1&b=2"));
    assert_eq!(p("REQUEST_URI").as_deref(), Some("/index.php?a=1&b=2"));
    assert_eq!(p("HTTP_HOST").as_deref(), Some("t"));
    assert_eq!(p("GATEWAY_INTERFACE").as_deref(), Some("CGI/1.1"));
    assert!(p("SERVER_SOFTWARE")
        .as_deref()
        .unwrap_or("")
        .starts_with("anginx/"));
    assert_eq!(p("SERVER_PROTOCOL").as_deref(), Some("HTTP/1.1"));
    assert_eq!(p("FFASTCGI").as_deref(), Some("demo"));
    assert!(cap.body.is_empty());
}

#[test]
fn fastcgi_post_body_relay() {
    let root = test_root("fcgi-post");
    let resp = canned(
        "HTTP/1.1 200 OK",
        &["Content-Type: text/plain", "Content-Length: 2"],
        b"ok",
    );
    let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"POST /index.php HTTP/1.1\r\nHost: t\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello-fcgi")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(mr.body, b"ok");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    let cap = capture.lock().unwrap().clone().expect("responder 捕获");
    assert_eq!(cap.body, b"hello-fcgi");
    let p = |name: &str| {
        cap.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(p("REQUEST_METHOD").as_deref(), Some("POST"));
    assert_eq!(p("CONTENT_LENGTH").as_deref(), Some("10"));
    assert_eq!(
        p("CONTENT_TYPE").as_deref(),
        Some("application/x-www-form-urlencoded")
    );
}

#[test]
fn fastcgi_status_passthrough() {
    // a real responder response passes through as-is for any status
    // (cf. finish_proxy — no error_page intercept on real responses)
    let root = test_root("fcgi-status");
    let resp = canned(
        "HTTP/1.1 404 Not Found",
        &["Content-Type: text/plain", "Content-Length: 9"],
        b"not found",
    );
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /missing.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 404);
    assert_eq!(mr.body, b"not found");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fastcgi_premature_close_502() {
    // the responder accepts and drops without replying — cf. the
    // vendor's "upstream prematurely closed FastCGI stdout" → 502
    let root = test_root("fcgi-close");
    let (faddr, _capture, fh) = spawn_fake_fpm(Vec::new(), true);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 502);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fastcgi_large_response_multichunk() {
    // 200KB response across multiple STDOUT records — the scanner
    // accumulates across records/reads; the assembled body is exact
    let root = test_root("fcgi-big");
    let total = 200 * 1024usize;
    let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n".to_vec();
    head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut first = head.clone();
    first.extend_from_slice(&body[..4096]);
    chunks.push(first);
    for c in body[4096..].chunks(40960) {
        chunks.push(c.to_vec());
    }
    let chunk_refs: Vec<&[u8]> = chunks.iter().map(|c| c.as_slice()).collect();
    let resp = fpm_response(&chunk_refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    s.write_all(b"GET /big.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(mr.body.len(), total);
    assert_eq!(mr.body, body);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// The MSG_PEEK liveness probe behind pooled-connection reuse: an
/// idle connection (peer open, no pending data) reads as alive; a
/// connection whose peer closed reads as stale (EOF).
#[test]
fn fastcgi_conn_alive_probe() {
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
    assert!(
        HttpServer::fastcgi_conn_alive(a),
        "空闲连接（对端打开、无待决数据）应判存活"
    );
    // closing the peer → the probe reads EOF → stale
    unsafe {
        libc::close(b);
    }
    assert!(
        !HttpServer::fastcgi_conn_alive(a),
        "对端关闭后应判死亡（陈旧连接）"
    );
    unsafe {
        libc::close(a);
    }
}

/// `fastcgi_keep_conn on` → the responder connection is pooled after
/// a clean END_REQUEST and reused by the next request: the fake
/// responder must see ONE connection serving TWO requests.
#[test]
fn fastcgi_keep_conn_reuses_connection() {
    let root = test_root("fcgi-keepalive");
    let body = b"ok";
    let resp = canned(
        "HTTP/1.1 200 OK",
        &[
            "Content-Type: text/plain",
            &format!("Content-Length: {}", body.len()),
        ],
        body,
    );
    let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
    let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], true);
    let (jh, handle, addr) = spawn_config(config);
    // request 1 on its own client connection; reading the response to
    // completion guarantees the exchange finished (and the connection
    // was pooled) before request 2 arrives — no reuse race
    {
        let mut s = connect(addr);
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, body);
    }
    // request 2 on a fresh client connection → anginx must reuse the
    // pooled responder connection rather than open a new one
    {
        let mut s = connect(addr);
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, body);
    }
    assert_eq!(
        conns.load(Ordering::Relaxed),
        1,
        "keep_conn 应复用同一 responder 连接"
    );
    assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
    stop.store(true, Ordering::Relaxed);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// Negative control: `fastcgi_keep_conn off` → each request opens a
/// fresh responder connection (the responder sees TWO connections).
#[test]
fn fastcgi_no_keep_conn_opens_fresh_connection() {
    let root = test_root("fcgi-nokeepalive");
    let body = b"ok";
    let resp = canned(
        "HTTP/1.1 200 OK",
        &[
            "Content-Type: text/plain",
            &format!("Content-Length: {}", body.len()),
        ],
        body,
    );
    let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
    let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    for _ in 0..2 {
        let mut s = connect(addr);
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, body);
    }
    assert_eq!(
        conns.load(Ordering::Relaxed),
        2,
        "无 keep_conn → 每请求一条新连接"
    );
    assert_eq!(reqs.load(Ordering::Relaxed), 2);
    stop.store(true, Ordering::Relaxed);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fastcgi_gzip_filter_chain() {
    // the responder body rides the response-filter chain (cf.
    // finish_proxy): text/html + Accept-Encoding: gzip → compressed
    let root = test_root("fcgi-gzip");
    // a compressible body above the test config's min_length
    let body: Vec<u8> = std::iter::repeat_n(b'a', 4096).collect();
    let mut stream = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
    stream.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    stream.extend_from_slice(&body);
    let resp = fpm_response(&[&stream]);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], true);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(
        b"GET /index.php HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    let ce = mr
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.clone());
    assert_eq!(ce.as_deref(), Some("gzip"), "gzip 过滤器应作用于响应体");
    // gzip magic bytes — the body is genuinely compressed
    assert_eq!(&mr.body[..2], &[0x1f, 0x8b]);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fastcgi_split_path_info_relay() {
    // server-level split: /index.php/about → script /index.php +
    // PATH_INFO /about (cf. ngx_http_fastcgi_split's captures[])
    let root = test_root("fcgi-split");
    let body = b"path-info ok";
    let resp = canned(
        "HTTP/1.1 200 OK",
        &[
            "Content-Type: text/html",
            &format!("Content-Length: {}", body.len()),
        ],
        body,
    );
    let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config_split(
        faddr.to_string(),
        root.to_path_buf(),
        vec![],
        "^(.+\\.php)(/.+)$",
    );
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /index.php/about?x=1 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(mr.body, body);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    let cap = capture.lock().unwrap().clone().expect("responder 捕获");
    let p = |name: &str| {
        cap.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(p("SCRIPT_NAME").as_deref(), Some("/index.php"));
    assert_eq!(
        p("SCRIPT_FILENAME").as_deref(),
        Some(root.join("index.php").to_str().unwrap())
    );
    assert_eq!(p("PATH_INFO").as_deref(), Some("/about"));
    assert_eq!(
        p("PATH_TRANSLATED").as_deref(),
        Some(root.join("about").to_str().unwrap())
    );
    // DOCUMENT_URI keeps the full normalized path (cf. $document_uri
    // = r->uri); REQUEST_URI the raw URI + query (cf. r->unparsed_uri)
    assert_eq!(p("DOCUMENT_URI").as_deref(), Some("/index.php/about"));
    assert_eq!(p("REQUEST_URI").as_deref(), Some("/index.php/about?x=1"));
    assert_eq!(p("QUERY_STRING").as_deref(), Some("x=1"));
}

// ---- fastcgi streaming relay tests (C1: incremental response
// relay — the buffered path stays as the fallback) ----

/// A single STDOUT record wrapping `payload` — no END_REQUEST
/// (the premature-close / malformed-head scenarios: the stream
/// ends or fails before the terminal record).
fn fpm_stdout_record(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let pad = crate::fastcgi::padding_for(payload.len());
    crate::fastcgi::write_record_header(&mut out, crate::fastcgi::FCGI_STDOUT, payload.len(), pad);
    out.extend_from_slice(payload);
    out.extend_from_slice(&vec![0u8; pad]);
    out
}

/// Large response without CL/TE (the typical php-fpm shape) → the
/// streaming relay: the client framing is chunked (the buffered
/// path would re-frame with Content-Length — the TE marker proves
/// the relay path was taken); the body is exact across multiple
/// reads.
#[test]
fn fastcgi_streamed_large_response() {
    let root = test_root("fcgi-stream-big");
    let total = 200 * 1024usize;
    let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\r\n";
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.to_vec();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(40960) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    s.write_all(b"GET /big.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(
        mr.header("transfer-encoding"),
        Some("chunked"),
        "流式中继应重帧为 chunked（缓冲路径会给 CL）"
    );
    assert_eq!(mr.header("content-length"), None);
    assert_eq!(mr.body.len(), total);
    assert_eq!(mr.body, body, "流式分块内容应完整有序");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// The php-fpm shape (no status line, `Status:` header) with a large
/// body → the streaming relay: the status is inferred from the
/// header, the header is stripped, the body rides chunked.
#[test]
fn fastcgi_streamed_status_header_shape() {
    let root = test_root("fcgi-stream-status");
    let total = 100 * 1024usize;
    let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    let head = b"Status: 200 OK\r\nContent-Type: text/plain\r\n\r\n";
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.to_vec();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(40960) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200, "Status: 头应推断为响应状态");
    assert_eq!(mr.header("status"), None, "Status: 头不应转发给客户端");
    assert_eq!(mr.header("transfer-encoding"), Some("chunked"));
    assert_eq!(mr.body, body);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// App-declared `TE: chunked` + a large chunk-encoded body → the
/// relay decodes and re-encodes: the client sees one canonical
/// `TE: chunked` + the decoded body (the app's TE header does not
/// survive the filter — the pushed one is the single framing
/// header).
#[test]
fn fastcgi_streamed_chunked_app() {
    let root = test_root("fcgi-stream-chunked-app");
    let total = 100 * 1024usize;
    let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    // chunk-encode the body (4096-byte chunks + the terminating chunk)
    let mut encoded: Vec<u8> = Vec::new();
    for c in body.chunks(4096) {
        encoded.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
        encoded.extend_from_slice(c);
        encoded.extend_from_slice(b"\r\n");
    }
    encoded.extend_from_slice(b"0\r\n\r\n");
    let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    // the chunk framing spans STDOUT records (the decoder's internal
    // cache bridges the record boundaries)
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.to_vec();
    first.extend_from_slice(&encoded[..4096]);
    records.push(first);
    for c in encoded[4096..].chunks(40960) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    s.write_all(b"GET /chunked.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(mr.header("transfer-encoding"), Some("chunked"));
    assert_eq!(mr.body, body, "chunked 应用输出应解码后重帧转发");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// The responder sends the head + a partial body (Content-Length
/// declared larger) and closes without END_REQUEST → the mid-stream
/// premature close (headers already sent → the connection closes;
/// cf. "upstream prematurely closed FastCGI stdout").
#[test]
fn fastcgi_streamed_premature_close() {
    let root = test_root("fcgi-stream-premature");
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100000\r\n\r\n";
    let mut payload = head.to_vec();
    payload.extend_from_slice(&[b'x'; 100]);
    // one STDOUT record, no END_REQUEST — spawn_fake_fpm writes the
    // stream then drops (EOF)
    let resp = fpm_stdout_record(&payload);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /x.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let (status, headers) = read_head(&mut r);
    assert_eq!(status, 200, "头部已发出（流式转场先于 premature close）");
    let cl: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse().unwrap())
        .unwrap();
    assert_eq!(cl, 100000, "CL 应透传（应用头部）");
    let mut body = vec![0u8; 100000];
    let mut filled = 0;
    let mut eof = false;
    loop {
        match r.read(&mut body[filled..]) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => filled += n,
            Err(_) => break, // timeout/reset — not a clean close
        }
    }
    assert!(eof, "premature close 应关闭连接（FIN）");
    assert_eq!(filled, 100, "只应收到关闭前已发出的 100 字节");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A malformed head (a header line without the colon separator, no
/// END_REQUEST) → the streaming head parse rejects → 502 (equivalent
/// to the buffered path's assemble MalformedHeader).
#[test]
fn fastcgi_streamed_malformed_head_502() {
    let root = test_root("fcgi-stream-badhead");
    // a malformed head inside a well-framed STDOUT record, no
    // END_REQUEST — the head parse rejects before the terminal record
    let resp = fpm_stdout_record(b"garbage-line\r\n\r\n");
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /x.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 502, "非法头部应即时 502（无需等待 END_REQUEST）");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A gzip-eligible large response (text/html + Accept-Encoding:
/// gzip + gzip on) takes the buffered path (the relay bypasses the
/// compression filter chain): the output is genuinely compressed
/// and re-framed with Content-Length (no chunked TE).
#[test]
fn fastcgi_streamed_gzip_eligible_buffered() {
    let root = test_root("fcgi-stream-gzip");
    let total = 100 * 1024usize;
    let body: Vec<u8> = std::iter::repeat_n(b'a', total).collect();
    let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
    head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
    // the record cap is 65535 bytes — split the stream into records
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.clone();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(32768) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], true);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    s.write_all(
        b"GET /index.php HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    let ce = mr
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.clone());
    assert_eq!(
        ce.as_deref(),
        Some("gzip"),
        "gzip 适用响应应走缓冲路径（过滤器链压缩）"
    );
    assert_eq!(&mr.body[..2], &[0x1f, 0x8b], "响应体应真实压缩");
    assert_eq!(
        mr.header("transfer-encoding"),
        None,
        "缓冲路径不应出现 chunked TE"
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// An active sub_filter forces the buffered path on a
/// streaming-eligible fastcgi response (the relay bypasses the
/// response-filter chain that performs the replacement): the body
/// arrives with the substitution applied, Content-Length derived
/// from the final body, and no chunked re-framing.
#[test]
fn fastcgi_streamed_sub_filter_buffered() {
    let root = test_root("fcgi-stream-sub");
    let total = 100 * 1024usize;
    let body: Vec<u8> = std::iter::repeat_n(b'A', total).collect();
    let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
    head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
    // the record cap is 65535 bytes — split the stream into records
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.clone();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(32768) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    // sub ("AAAA" → "BB"): once → the first run shortens by 2
    let config = fcgi_config_sub(
        faddr.to_string(),
        root.to_path_buf(),
        vec![],
        ("AAAA".to_string(), "BB".to_string()),
    );
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(
        mr.header("transfer-encoding"),
        None,
        "sub_filter 激活响应应走缓冲路径（无流式 chunked 重框架）"
    );
    assert_eq!(mr.body.len(), total - 2, "替换后体长 = 原长 - 2（AAAA→BB）");
    assert_eq!(&mr.body[..2], b"BB", "替换应已应用（首处 AAAA → BB）");
    assert!(
        mr.body[2..].iter().all(|&b| b == b'A'),
        "其余字节应保持原样（once 语义）"
    );
    assert_eq!(
        mr.header("content-length")
            .and_then(|v| v.parse::<usize>().ok()),
        Some(total - 2),
        "Content-Length 应为替换后的体长（serialize 派生）"
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// Content-Length consistency when the replacement changes the body
/// length: the responder's own CL header must not survive the splice
/// (nginx parity — ngx_http_sub_header_filter clears it; a stale CL
/// would truncate the delivery).
#[test]
fn fastcgi_sub_filter_content_length() {
    let root = test_root("fcgi-sub-cl");
    // body "foo foo" (7 bytes), the responder declares Content-Length: 7
    let resp = canned(
        "HTTP/1.1 200 OK",
        &["Content-Type: text/html", "Content-Length: 7"],
        b"foo foo",
    );
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    // sub ("foo" → "foooo"): once → the body grows 7 → 9
    let config = fcgi_config_sub(
        faddr.to_string(),
        root.to_path_buf(),
        vec![],
        ("foo".to_string(), "foooo".to_string()),
    );
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let mr = read_message(&mut r);
    assert_eq!(mr.status, 200);
    assert_eq!(
        mr.body,
        b"foooo foo".to_vec(),
        "替换后的完整体应送达（CL 不得截断）"
    );
    assert_eq!(
        mr.header("content-length")
            .and_then(|v| v.parse::<usize>().ok()),
        Some(9),
        "Content-Length 应为替换后的体长 9（非上游陈旧的 7）"
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// `fastcgi_keep_conn` + a large streamed response: the fd is pooled
/// at the streaming finalize (clean END_REQUEST) → the second
/// request reuses the same responder connection.
#[test]
fn fastcgi_stream_keep_conn_pooling() {
    let root = test_root("fcgi-stream-keepalive");
    let total = 100 * 1024usize;
    let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n";
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.to_vec();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(40960) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
    let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], true);
    let (jh, handle, addr) = spawn_config(config);
    // request 1: reading the response to completion guarantees the
    // exchange finished (and the fd was pooled at the finalize) before
    // request 2 arrives — the write CQE (finalize) completes before the
    // second request's CQEs (causality: the client reads the response
    // before sending the next request)
    {
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body.len(), total);
        assert_eq!(mr.body, body);
    }
    // request 2 on a fresh client connection → anginx must reuse the
    // pooled responder connection
    {
        let mut s = connect(addr);
        s.set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        s.write_all(b"GET /index.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mr = read_message(&mut r);
        assert_eq!(mr.status, 200);
        assert_eq!(mr.body, body);
    }
    assert_eq!(
        conns.load(Ordering::Relaxed),
        1,
        "keep_conn 应复用同一 responder 连接（流式 finalize 回池）"
    );
    assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
    stop.store(true, Ordering::Relaxed);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// Streaming-relay partial-write resubmission must keep the responder
/// session alive (mirrors the proxy's partial-write test — dropping
/// the session would close the responder fd mid-stream and leave the
/// next write CQE panicking on the session expect).
#[test]
fn fastcgi_stream_write_partial_keeps_session() {
    let root = test_root("fcgi-stream-partial");
    let mut server = HttpServer::bind(fcgi_config(
        "127.0.0.1:1".to_string(),
        root.clone(),
        vec![],
        false,
    ))
    .unwrap();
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
    let sess = Box::new(FastcgiSession {
        sockaddr: unsafe { mem::zeroed() },
        sa_len: 0,
        fd: up_fd, // a live responder fd — the partial branch must not close it
        phase: FastcgiPhase::Reading,
        read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
        req_buf: Vec::new(),
        req_off: 0,
        scanner: RecordScanner::new(),
        timeouts: ProxyTimeouts::default(),
        pool_key: None,
        head: HeadParser::new(),
        stream: Some(FastcgiStreamState {
            framing: StreamFraming::Length { total: 100 },
            sent: 0,
            finishing: false,
            end_seen: false,
            version: HttpVersion::HTTP_1_1,
            status: 200,
            headers: Vec::new(),
            keep_alive: false,
        }),
    });
    let mut conn = HttpConn::new(cl_fd, "127.0.0.1:1".parse().unwrap());
    conn.state = ConnState::FastcgiStreaming;
    conn.fastcgi = Some(sess);
    conn.write_buf = vec![0u8; 100];
    let cookie = server.slab.insert(Task::Conn(conn));
    // partial completion: 40 of 100 bytes sent → resubmit the remainder
    server.on_fastcgi_stream_write(40, cookie);
    assert!(
        unsafe { libc::fcntl(up_fd, libc::F_GETFD) } >= 0,
        "部分写重提交不得关闭 responder fd（会话丢失 → 下一次写 CQE panic）"
    );
    let _ = fs::remove_dir_all(&root);
}

/// Incremental delivery: the responder sends the head + the first
/// body chunk, pauses 500ms, then sends the rest — the client reads
/// the first chunk within a 250ms window (the buffered path would
/// hold everything until END_REQUEST → the read times out).
#[test]
fn fastcgi_streamed_incremental_delivery() {
    let root = test_root("fcgi-stream-incremental");
    let c1: Vec<u8> = std::iter::repeat_n(b'x', 4096).collect();
    let c2: Vec<u8> = std::iter::repeat_n(b'y', 4096).collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (r1, r2) = (c1.clone(), c2.clone());
    let fh = std::thread::spawn(move || {
        let (mut stream, _) = match listener.accept() {
            Ok(v) => v,
            Err(_) => return,
        };
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        if !read_fastcgi_request(&mut stream).unwrap_or(false) {
            return;
        }
        // record 1: head + the first body chunk
        let mut rec = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n".to_vec();
        rec.extend_from_slice(&r1);
        let mut out: Vec<u8> = Vec::new();
        let pad = crate::fastcgi::padding_for(rec.len());
        crate::fastcgi::write_record_header(&mut out, crate::fastcgi::FCGI_STDOUT, rec.len(), pad);
        out.extend_from_slice(&rec);
        out.extend_from_slice(&vec![0u8; pad]);
        if stream.write_all(&out).is_err() {
            return;
        }
        let _ = stream.flush();
        // the pause: the second write (and END_REQUEST) come later
        std::thread::sleep(std::time::Duration::from_millis(500));
        // record 2: the second chunk + END_REQUEST
        let mut out2: Vec<u8> = Vec::new();
        let pad = crate::fastcgi::padding_for(r2.len());
        crate::fastcgi::write_record_header(&mut out2, crate::fastcgi::FCGI_STDOUT, r2.len(), pad);
        out2.extend_from_slice(&r2);
        out2.extend_from_slice(&vec![0u8; pad]);
        crate::fastcgi::write_record_header(&mut out2, crate::fastcgi::FCGI_END_REQUEST, 8, 0);
        out2.extend_from_slice(&0u32.to_be_bytes());
        out2.push(0);
        out2.extend_from_slice(&[0u8; 3]);
        let _ = stream.write_all(&out2);
        let _ = stream.flush();
        drop(stream);
    });
    let config = fcgi_config(addr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    // the 250ms window: the first chunk must arrive well within it
    // (the responder pauses 500ms before the second write)
    s.set_read_timeout(Some(std::time::Duration::from_millis(250)))
        .unwrap();
    s.write_all(b"GET /x.php HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let (status, headers) = read_head(&mut r);
    assert_eq!(status, 200);
    assert!(
        headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v == "chunked"),
        "无 CL/TE 应用输出应流式重帧为 chunked"
    );
    // the first chunk: readable within the window (incremental proof)
    let mut line = String::new();
    r.read_line(&mut line)
        .expect("首块应在 responder 停顿结束前送达（增量中继）");
    let size = usize::from_str_radix(line.trim(), 16).expect("chunk 尺寸行");
    let mut data = vec![0u8; size + 2];
    r.read_exact(&mut data).expect("chunk 数据");
    assert_eq!(&data[..size], &c1[..size.min(c1.len())]);
    // drain the rest (the timeout lifts — the second write comes after
    // the pause; SO_RCVTIMEO is socket-wide, the clone shares it)
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut out: Vec<u8> = Vec::new();
    loop {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let size = usize::from_str_radix(line.trim(), 16).unwrap();
        if size == 0 {
            let mut t = String::new();
            r.read_line(&mut t).unwrap();
            break;
        }
        let mut data = vec![0u8; size + 2];
        r.read_exact(&mut data).unwrap();
        out.extend_from_slice(&data[..size]);
    }
    let mut body = c1.clone();
    body.extend_from_slice(&out);
    let mut want = c1.clone();
    want.extend_from_slice(&c2);
    assert_eq!(body, want, "增量送达的完整体应精确有序");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- h2 client × FastCGI (the stream-task fastcgi backend —
// docs/h2-fastcgi.md): the h2 wire rules + the relay parity ----

/// h2c basic GET: 200 + exact body, the app headers forwarded, and
/// the params carry the h2 request elements (SERVER_PROTOCOL =
/// HTTP/2.0 — the phase engine is protocol-agnostic, cf. the
/// design record §2.4).
#[test]
fn h2c_fastcgi_basic() {
    let root = test_root("h2-fcgi-basic");
    let body = b"<html>hello from php</html>";
    let resp = canned(
        "HTTP/1.1 200 OK",
        &[
            "Content-Type: text/html",
            &format!("Content-Length: {}", body.len()),
        ],
        body,
    );
    let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(
        faddr.to_string(),
        root.to_path_buf(),
        vec![("FFASTCGI".to_string(), "demo".to_string())],
        false,
    );
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php?a=1", addr);
    let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
    assert!(out.contains("HTTP/2 200"), "h2 状态异常: {:?}", out);
    assert!(
        out.to_lowercase().contains("content-type: text/html"),
        "头部转发异常: {:?}",
        out
    );
    assert!(
        out.contains(std::str::from_utf8(body).unwrap()),
        "响应体异常: {:?}",
        out
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    let cap = capture.lock().unwrap().clone().expect("responder 捕获");
    let p = |name: &str| {
        cap.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(p("REQUEST_METHOD").as_deref(), Some("GET"));
    assert_eq!(
        p("SERVER_PROTOCOL").as_deref(),
        Some("HTTP/2.0"),
        "h2 请求应以 HTTP/2.0 协议参数下行"
    );
    assert_eq!(p("QUERY_STRING").as_deref(), Some("a=1"));
    assert_eq!(p("FFASTCGI").as_deref(), Some("demo"));
    assert!(cap.body.is_empty());
}

/// The php-fpm `Status:`-header shape (no status line) under h2:
/// the deferred inference drives the HEADERS `:status`, and the
/// `Status:` entry never rides to the client (the
/// fastcgi_hide_headers parity).
#[test]
fn h2c_fastcgi_status_header_shape() {
    let root = test_root("h2-fcgi-status");
    let body = b"not found";
    // the php-fpm shape: the Status: header, no status line
    let mut stream = b"Status: 404 Not Found\r\nContent-Type: text/plain\r\n".to_vec();
    stream.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    stream.extend_from_slice(body);
    let resp = fpm_response(&[&stream]);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
    assert!(
        out.contains("HTTP/2 404"),
        "Status: 推断应驱动 :status: {:?}",
        out
    );
    assert!(out.contains("not found"), "响应体异常: {:?}", out);
    assert!(
        !out.to_lowercase().contains("status:"),
        "Status: 头部不应透传: {:?}",
        out
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A large chunked responder response under h2: the streaming relay
/// decodes + re-frames as window-gated DATA frames — curl receives
/// the exact body (no chunked TE on the h2 wire; the framing is
/// carried by END_STREAM).
#[test]
fn h2c_fastcgi_streamed_large() {
    let root = test_root("h2-fcgi-stream");
    let total = 100 * 1024usize;
    let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    // chunk-encode the body (4096-byte chunks + the terminating chunk)
    let mut encoded: Vec<u8> = Vec::new();
    for c in body.chunks(4096) {
        encoded.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
        encoded.extend_from_slice(c);
        encoded.extend_from_slice(b"\r\n");
    }
    encoded.extend_from_slice(b"0\r\n\r\n");
    let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    // the chunk framing spans STDOUT records (the decoder's internal
    // cache bridges the record boundaries)
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.to_vec();
    first.extend_from_slice(&encoded[..4096]);
    records.push(first);
    for c in encoded[4096..].chunks(32768) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/chunked.php", addr);
    // raw bytes (the body pattern is not valid UTF-8 throughout)
    let out = std::process::Command::new("curl")
        .args(["-sS", "--max-time", "20", "--http2-prior-knowledge"])
        .arg(&url)
        .output()
        .expect("curl 不可用");
    assert!(
        out.status.success(),
        "curl 失败: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.stdout, body,
        "h2 流式中继应精确送达解码体（DATA 帧重框架）"
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// An active sub_filter forces the buffered path on a
/// streaming-eligible h2 fastcgi response (the relay bypasses the
/// response-filter chain that performs the replacement): the DATA
/// frames carry the replaced body (CL derived from the final
/// length).
#[test]
fn h2c_fastcgi_streamed_sub_filter_buffered() {
    let root = test_root("h2-fcgi-sub");
    let total = 100 * 1024usize;
    let body: Vec<u8> = std::iter::repeat_n(b'A', total).collect();
    let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
    head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.clone();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(32768) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    // sub ("AAAA" → "BB"): once → the first run shortens by 2
    let config = fcgi_config_sub(
        faddr.to_string(),
        root.to_path_buf(),
        vec![],
        ("AAAA".to_string(), "BB".to_string()),
    );
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    let out = std::process::Command::new("curl")
        .args(["-sS", "--max-time", "20", "--http2-prior-knowledge"])
        .arg(&url)
        .output()
        .expect("curl 不可用");
    assert!(
        out.status.success(),
        "curl 失败: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // expected body: "BB" + the remaining A's (the first AAAA run replaced)
    let mut expected = b"BB".to_vec();
    expected.extend_from_slice(&body[4..]);
    assert_eq!(
        out.stdout, expected,
        "h2 缓冲路径应送达替换后的完整体（DATA 帧重框架）"
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// h2 POST: the buffered request body feeds the STDIN stream (the
/// event carries it — cf. the design record D6) and the params
/// carry CONTENT_LENGTH / CONTENT_TYPE.
#[test]
fn h2c_fastcgi_post_body() {
    let root = test_root("h2-fcgi-post");
    let resp = canned(
        "HTTP/1.1 200 OK",
        &["Content-Type: text/plain", "Content-Length: 2"],
        b"ok",
    );
    let (faddr, capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    let out = std::process::Command::new("curl")
        .args([
            "-s",
            "--max-time",
            "10",
            "--http2-prior-knowledge",
            "-H",
            "Content-Type: application/x-www-form-urlencoded",
            "--data",
            "hello-fcgi",
        ])
        .arg(&url)
        .output()
        .expect("curl 不可用");
    assert_eq!(out.stdout, b"ok");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    let cap = capture.lock().unwrap().clone().expect("responder 捕获");
    assert_eq!(cap.body, b"hello-fcgi");
    let p = |name: &str| {
        cap.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(p("REQUEST_METHOD").as_deref(), Some("POST"));
    assert_eq!(p("CONTENT_LENGTH").as_deref(), Some("10"));
    assert_eq!(
        p("CONTENT_TYPE").as_deref(),
        Some("application/x-www-form-urlencoded")
    );
}

/// `fastcgi_keep_conn` under h2: two sequential requests (separate
/// client conns) reuse one pooled responder connection (the
/// clean-END_REQUEST pooling at the h2 completion).
#[test]
fn h2c_fastcgi_keep_conn_pool() {
    let root = test_root("h2-fcgi-keepalive");
    let resp = canned(
        "HTTP/1.1 200 OK",
        &["Content-Type: text/plain", "Content-Length: 2"],
        b"ok",
    );
    let (faddr, conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
    let config = fcgi_config_keep_conn(faddr.to_string(), root.to_path_buf(), vec![], true);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    for _ in 0..2 {
        let out = curl_h2(&["--http2-prior-knowledge"], &url);
        assert_eq!(out, "ok");
    }
    assert_eq!(
        conns.load(Ordering::Relaxed),
        1,
        "keep_conn 应在 h2 流任务间复用 responder 连接"
    );
    assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
    stop.store(true, Ordering::Relaxed);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A gzip-eligible response under h2 takes the buffered path (the
/// relay bypasses the compression filter chain): the body is
/// genuinely compressed (content-encoding: gzip rides; curl
/// --compressed decompresses it back to the original).
#[test]
fn h2c_fastcgi_gzip_buffered() {
    let root = test_root("h2-fcgi-gzip");
    let total = 100 * 1024usize;
    let body: Vec<u8> = std::iter::repeat_n(b'a', total).collect();
    let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
    head.extend_from_slice(format!("Content-Length: {}\r\n\r\n", total).as_bytes());
    // the record cap is 65535 bytes — split the stream into records
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.clone();
    first.extend_from_slice(&body[..4096]);
    records.push(first);
    for c in body[4096..].chunks(32768) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], true);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    let out = std::process::Command::new("curl")
        .args([
            "-s",
            "--max-time",
            "20",
            "--http2-prior-knowledge",
            "--compressed",
            "-i",
        ])
        .arg(&url)
        .output()
        .expect("curl 不可用");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let sep = text.find("\r\n\r\n").expect("头部块");
    let headers_txt = text[..sep].to_lowercase();
    let body_txt = &text[sep + 4..];
    assert!(
        headers_txt.contains("content-encoding: gzip"),
        "gzip 适用响应应走缓冲路径（过滤器链压缩）: {:?}",
        headers_txt
    );
    assert_eq!(body_txt.len(), total, "--compressed 解压后应还原原始体");
    assert!(body_txt.bytes().all(|b| b == b'a'), "解压体内容异常");
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// Responder failure under h2 (accept-then-close): the buffered
/// period hits EOF without END_REQUEST → the 502 error frames
/// (nothing sent yet → HEADERS + DATA, cf. the special-response
/// path).
#[test]
fn h2c_fastcgi_upstream_failure_502() {
    let root = test_root("h2-fcgi-fail");
    let (faddr, _capture, fh) = spawn_fake_fpm(Vec::new(), true);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
    assert!(
        out.contains("HTTP/2 502"),
        "responder 静默关闭应 502（错误帧路径）: {:?}",
        out
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// Mid-stream premature close under h2 (headers already sent):
/// END_REQUEST never arrives → RST_STREAM (the per-stream failure
/// analog of the HTTP/1 path's connection close — cf. h2_fail).
#[test]
fn h2c_fastcgi_premature_close_rst() {
    let root = test_root("h2-fcgi-premature");
    // head + a partial body (CL declared larger), no END_REQUEST —
    // spawn_fake_fpm writes the stream then drops (EOF)
    let mut payload =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100000\r\n\r\n".to_vec();
    payload.extend_from_slice(&[b'x'; 100]);
    let resp = fpm_stdout_record(&payload);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    // raw h2 client: preface + SETTINGS + HEADERS(END_STREAM GET);
    // consume nothing — read the frames until the wire goes quiet
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    use crate::h2::frame::{flags, write_frame, FrameType};
    let mut req = PREFACE.to_vec();
    write_frame(FrameType::Settings, 0, 0, &[], &mut req);
    let mut block = Vec::new();
    for (n, v) in [
        (":method", &b"GET"[..]),
        (":path", &b"/x.php"[..]),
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
    let buf = drain_to(&s, Duration::from_millis(400), Duration::from_secs(5));
    // parse frames: HEADERS + DATA(100) + RST_STREAM expected
    let mut data_total = 0usize;
    let mut rst = false;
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
            0x0 => data_total += len,
            0x3 => rst = true,
            _ => {}
        }
        off += 9 + len;
    }
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    assert_eq!(
        headers_count, 1,
        "头部应先发出（流式转场先于 premature close）"
    );
    assert_eq!(data_total, 100, "只应收到关闭前已发出的 100 字节");
    assert!(rst, "流中过早关闭应 RST_STREAM（头部已发 → 不能改写状态）");
}

/// h2 fastcgi relay window boundary (raw-frame client — the
/// discriminating control, cf. the proxy's boundary test): the
/// client advertises the default 65535 window, consumes nothing and
/// never sends a WINDOW_UPDATE — the gated relay emits exactly the
/// credit and then waits in silence.
#[test]
fn h2c_fastcgi_window_boundary_holds_at_credit() {
    let big: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
    let root = test_root("h2-fcgi-window");
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
        big.len()
    )
    .into_bytes();
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut first = head.clone();
    first.extend_from_slice(&big[..4096]);
    records.push(first);
    for c in big[4096..].chunks(32768) {
        records.push(c.to_vec());
    }
    let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
    let resp = fpm_response(&refs);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    // preface + SETTINGS + HEADERS(END_STREAM) — GET /x.php; no
    // WINDOW_UPDATE is ever sent (the literal new-name form keeps
    // the test independent of the encoder API)
    use crate::h2::frame::{flags, write_frame, FrameType};
    let mut req = PREFACE.to_vec();
    write_frame(FrameType::Settings, 0, 0, &[], &mut req);
    let mut block = Vec::new();
    for (n, v) in [
        (":method", &b"GET"[..]),
        (":path", &b"/x.php"[..]),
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
    let buf = drain_to(&s, Duration::from_millis(400), Duration::from_secs(5));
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
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    // credit = the default 65535 window (both levels); an ungated
    // relay would have pushed the full 200000 into the buffer
    assert_eq!(
        data_total, 65535,
        "门控中继应止于额度边界（未门控: 200000）"
    );
}

/// Two concurrent streams on one h2 conn (the single-active-stream
/// queue): both fastcgi streams complete in serialization order —
/// the queue element carries the fastcgi backend (cf. D1).
#[test]
fn h2c_fastcgi_queued_streams() {
    let root = test_root("h2-fcgi-queue");
    let resp = canned(
        "HTTP/1.1 200 OK",
        &["Content-Type: text/plain", "Content-Length: 2"],
        b"ok",
    );
    let (faddr, _conns, reqs, stop, fh) = spawn_keepalive_fpm(resp);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    // raw h2 client: two streams in one batch (sid 1 + sid 3)
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    use crate::h2::frame::{flags, write_frame, FrameType};
    let mut req = PREFACE.to_vec();
    write_frame(FrameType::Settings, 0, 0, &[], &mut req);
    for sid in [1u32, 3] {
        let mut block = Vec::new();
        for (n, v) in [
            (":method", &b"GET"[..]),
            (":path", &b"/x.php"[..]),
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
    // parse: two HEADERS + the DATA payloads (both "ok") + END_STREAM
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
    stop.store(true, Ordering::Relaxed);
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
    assert_eq!(headers_count, 2, "两个流都应收到 HEADERS");
    assert_eq!(
        data_total,
        b"okok"[..],
        "两个流式响应体都应精确送达（队列串行化）"
    );
    assert_eq!(reqs.load(Ordering::Relaxed), 2, "两个请求都应被服务");
}

/// A no-body responder response (204) under h2: the buffered path
/// (the framing is ineligible) → HEADERS(END_STREAM), no DATA.
#[test]
fn h2c_fastcgi_no_body_204() {
    let root = test_root("h2-fcgi-204");
    let resp = fpm_response(&[b"HTTP/1.1 204 No Content\r\n\r\n"]);
    let (faddr, _capture, fh) = spawn_fake_fpm(resp, false);
    let config = fcgi_config(faddr.to_string(), root.to_path_buf(), vec![], false);
    let (jh, handle, addr) = spawn_config(config);
    let url = format!("http://{}/index.php", addr);
    let out = curl_h2(&["--http2-prior-knowledge", "-i"], &url);
    assert!(
        out.starts_with("HTTP/2 204"),
        "204 应经 HEADERS(END_STREAM) 送达: {:?}",
        out
    );
    let sep = out.find("\r\n\r\n").map(|i| i + 4).unwrap_or(out.len());
    assert!(
        out[sep..].trim().is_empty(),
        "204 不应携带响应体: {:?}",
        out
    );
    handle.stop();
    jh.join().unwrap();
    fh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

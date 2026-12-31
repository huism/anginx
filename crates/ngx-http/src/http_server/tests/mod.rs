//! Tests for the http_server module internals: the shared harness
//! lives in this file; per-domain test modules are declared below.
//! As descendants of `http_server`, the test tree keeps access to
//! the module's private items.
mod fastcgi;
mod filters;
mod h1;
mod h2;
mod misc;
mod request;
mod server;
mod static_file;
mod timeout;
mod tls;
mod upstream;

use super::*;
use crate::config::{AccessLogConfig, LocationConfig, LocationKind};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

/// Test root directory (unique per-test name to avoid
/// interference between parallel tests).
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
            locations: vec![],
            etag,
            autoindex,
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
        access_log,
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
    })
}

/// Start the server thread; returns (join handle, stop handle,
/// listen address).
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

/// Spawn on a pre-bound listener (shared-listener scenario — several
/// servers declare the listener's actual address, forming one
/// listener group; cf. the nginx per-addr_conf virtual-server set).
fn spawn_with_listener(
    config: Arc<HttpConfig>,
    listener: Listener,
) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
    let addr = listener.addr;
    let mut server = HttpServer::with_listener(config, listener).unwrap();
    let handle = server.handle();
    let jh = std::thread::spawn(move || {
        server.run().expect("server run failed");
    });
    (jh, handle, addr)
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

/// Read status line + headers (HEAD response scenario:
/// Content-Length present but no body).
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

/// Read a full HTTP message (status line + headers +
/// Content-Length body).
fn read_message(r: &mut BufReader<TcpStream>) -> Resp {
    let (status, headers) = read_head(r);
    // chunked response decoding (cf. the streaming proxy client framing)
    let chunked = headers
        .iter()
        .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    let body = if chunked {
        read_chunked_body(r)
    } else {
        let cl: usize = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0u8; cl];
        if cl > 0 {
            r.read_exact(&mut body).unwrap();
        }
        body
    };
    Resp {
        status,
        headers,
        body,
    }
}

/// chunked body reading (test-side decoding: size line, data,
/// and CRLF up to the terminating chunk).
fn read_chunked_body(r: &mut BufReader<TcpStream>) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "chunked 读取遇 EOF");
        let size = usize::from_str_radix(line.trim(), 16).unwrap();
        if size == 0 {
            // terminating chunk (the trailer section reads to the blank line)
            loop {
                let mut t = String::new();
                let n = r.read_line(&mut t).unwrap();
                assert!(n > 0);
                if t.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        let mut data = vec![0u8; size + 2]; // +CRLF
        r.read_exact(&mut data).unwrap();
        out.extend_from_slice(&data[..size]);
    }
    out
}

// ---- error_page end-to-end ----

fn server_config_with_error_pages(
    root: &Path,
    server_level: Option<Vec<ErrorPageConfig>>,
    http_level: Vec<ErrorPageConfig>,
) -> Arc<HttpConfig> {
    Arc::new(HttpConfig {
        sub_filter: Default::default(),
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
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: server_level,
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
        error_pages: http_level,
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
    })
}

// ---- error_page × upstream failure (synthesized statuses) ----

/// Inline proxy config for the error_page × upstream tests:
/// server-level proxy_pass + optional read-timeout override +
/// error_page lists at both inheritance levels.
fn proxy_error_page_config(
    root: &Path,
    backend_port: u16,
    read_timeout: Option<Duration>,
    server_level: Option<Vec<ErrorPageConfig>>,
    http_level: Vec<ErrorPageConfig>,
) -> Arc<HttpConfig> {
    Arc::new(HttpConfig {
        sub_filter: Default::default(),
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
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: server_level,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: Some(pp("127.0.0.1", backend_port, None)),
            proxy_timeout: crate::config::ProxyTimeoutOverride {
                read: read_timeout,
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
        error_pages: http_level,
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
    })
}

/// Read until the peer closes (EOF), the wire goes quiet (`idle`
/// without data), or the budget expires — the shared drain of the
/// socket-pressure tests (a write that hits EAGAIN must wait for
/// POLLOUT and complete once the peer drains, cf. ngx_retry_write;
/// a dropped write closes short or stalls until the budget).
fn drain_to(mut s: &TcpStream, idle: Duration, budget: Duration) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 16384];
    let deadline = Instant::now() + budget;
    let mut last_data = Instant::now();
    while Instant::now() < deadline {
        match s.read(&mut tmp) {
            Ok(0) => break, // peer closed (Connection: close)
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                last_data = Instant::now();
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if last_data.elapsed() >= idle {
                    break;
                }
            }
            Err(_) => break, // reset/error — the assert below reports
        }
    }
    buf
}

// ---- proxy_pass e2e ----

/// One-shot upstream backend: accept one connection → read the
/// request (incl. CL body) → send the raw request bytes into the
/// channel → write the `resp` product → half-close the write
/// side (mirrors upstream `Connection: close` semantics).
/// Read one full upstream request (header block + CL body
/// remainder), returning the raw bytes; EOF → None.
fn read_upstream_request_opt(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
        if let Some(hs) = head_end {
            let head = String::from_utf8_lossy(&buf[..hs]).into_owned();
            let cl: usize = head
                .lines()
                .skip(1)
                .filter_map(|l| l.split_once(':'))
                .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.trim().parse().unwrap_or(0))
                .next()
                .unwrap_or(0);
            let mut have = buf.len() - hs;
            while have < cl {
                let n = stream.read(&mut tmp).ok()?;
                if n == 0 {
                    return None;
                }
                buf.extend_from_slice(&tmp[..n]);
                have += n;
            }
            return Some(buf);
        }
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn read_upstream_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    read_upstream_request_opt(stream).expect("backend: unexpected EOF reading request")
}

/// Backend connection finish: write the response (lenient — the
/// peer may already be closed on timeout paths) → half-close the
/// write side → drain the remainder.
fn backend_finish(stream: &mut std::net::TcpStream, resp: &[u8]) {
    let _ = stream.write_all(resp);
    let _ = stream.flush();
    // half-closed write end → peer reads EOF (UntilClose framing decision)
    let _ = stream.shutdown(std::net::Shutdown::Write);
    // drain the peer's remainder (non-blocking: short timeout)
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut sink = [0u8; 64];
    while let Ok(n) = stream.read(&mut sink) {
        if n == 0 {
            break;
        }
    }
}

/// Backend listener + request-collection channel.
fn bind_backend() -> (
    std::net::TcpListener,
    std::sync::mpsc::Sender<Vec<u8>>,
    std::sync::mpsc::Receiver<Vec<u8>>,
) {
    use std::sync::mpsc;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (tx, rx) = mpsc::channel();
    (listener, tx, rx)
}

fn spawn_backend<F: Fn(&[u8]) -> Vec<u8> + Send + 'static>(
    resp: F,
) -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
    let (listener, tx, rx) = bind_backend();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let buf = read_upstream_request(&mut stream);
        let _ = tx.send(buf.clone());
        let resp = resp(&buf);
        backend_finish(&mut stream, &resp);
    });
    (addr, rx)
}

/// Multi-connection backend: accept `n` connections, serving
/// each once (for no-pool-reuse / keepalive-disabled scenarios —
/// a dedicated upstream connection per stream).
fn spawn_backend_n<F: Fn(&[u8]) -> Vec<u8> + Send + 'static>(resp: F, n: usize) -> SocketAddr {
    let (listener, _tx, _rx) = bind_backend();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let (mut stream, _) = match listener.accept() {
                Ok(s) => s,
                Err(_) => break,
            };
            let buf = read_upstream_request(&mut stream);
            let resp = resp(&buf);
            backend_finish(&mut stream, &resp);
        }
    });
    addr
}

/// keepalive backend: after accepting one connection, loop
/// receiving requests **on the same connection** (mirrors real
/// upstream keepalive semantics — no half-close after the
/// response). The thread ends when the peer closes (server
/// stop).
fn spawn_backend_keepalive(resp: Vec<u8>) -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
    let (listener, tx, rx) = bind_backend();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        while let Some(buf) = read_upstream_request_opt(&mut stream) {
            let _ = tx.send(buf);
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
        }
    });
    (addr, rx)
}

fn proxy_config(
    server_pp: Option<crate::config::ProxyPassConfig>,
    locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
) -> Arc<HttpConfig> {
    proxy_config_up(Vec::new(), server_pp, locs)
}

fn proxy_config_up(
    upstreams: Vec<crate::config::UpstreamConfig>,
    server_pp: Option<crate::config::ProxyPassConfig>,
    locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
) -> Arc<HttpConfig> {
    proxy_config_inner(None, upstreams, server_pp, locs)
}

fn proxy_config_inner(
    sub: Option<crate::config::SubFilterOverride>,
    upstreams: Vec<crate::config::UpstreamConfig>,
    server_pp: Option<crate::config::ProxyPassConfig>,
    locs: Vec<(String, Option<crate::config::ProxyPassConfig>)>,
) -> Arc<HttpConfig> {
    Arc::new(HttpConfig {
        sub_filter: sub.unwrap_or_default(),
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
            locations: locs
                .into_iter()
                .map(|(prefix, pp)| LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::Prefix,
                    fastcgi: Default::default(),
                    regex: None,
                    if_modified_since: None,
                    prefix,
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
                })
                .collect(),
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: server_pp,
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
        upstreams,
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
    })
}

fn pp(host: &str, port: u16, uri: Option<&str>) -> crate::config::ProxyPassConfig {
    crate::config::ProxyPassConfig {
        host: host.to_string(),
        port,
        uri: uri.map(String::from),
    }
}

// ---- fastcgi module pipeline tests (fake responder — a protocol
// mirror of php-fpm; cf. ngx_http_fastcgi_module) ----

/// Responder reply stream: STDOUT chunks (each padded) + END_REQUEST.
fn fpm_response(chunks: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in chunks {
        let pad = crate::fastcgi::padding_for(c.len());
        crate::fastcgi::write_record_header(&mut out, crate::fastcgi::FCGI_STDOUT, c.len(), pad);
        out.extend_from_slice(c);
        out.extend_from_slice(&vec![0u8; pad]);
    }
    // END_REQUEST: app_status 0 + protocol_status COMPLETE
    crate::fastcgi::write_record_header(&mut out, crate::fastcgi::FCGI_END_REQUEST, 8, 0);
    out.extend_from_slice(&0u32.to_be_bytes());
    out.push(0);
    out.extend_from_slice(&[0u8; 3]);
    out
}

/// Decode a PARAMS blob (name/value length-prefixed pairs).
fn decode_params(blob: &[u8]) -> Vec<(String, String)> {
    let read_len = |b: &[u8], i: usize| -> (usize, usize) {
        if b[i] < 128 {
            (b[i] as usize, i + 1)
        } else {
            (
                ((b[i] as usize & 0x7f) << 24)
                    | ((b[i + 1] as usize) << 16)
                    | ((b[i + 2] as usize) << 8)
                    | b[i + 3] as usize,
                i + 4,
            )
        }
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < blob.len() {
        let (nl, i1) = read_len(blob, i);
        let (vl, i2) = read_len(blob, i1);
        out.push((
            String::from_utf8_lossy(&blob[i2..i2 + nl]).into_owned(),
            String::from_utf8_lossy(&blob[i2 + nl..i2 + nl + vl]).into_owned(),
        ));
        i = i2 + nl + vl;
    }
    out
}

/// What the fake responder captured from one request.
#[derive(Default, Clone)]
struct FpmCapture {
    params: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Spawn the fake responder: accepts one connection, reads the
/// request opening (PARAMS accumulation + STDIN until the empty
/// terminator), records the capture, and replies with the canned
/// response stream. `close_silent` accepts and drops the connection
/// without replying (the premature-close scenario).
fn spawn_fake_fpm(
    response: Vec<u8>,
    close_silent: bool,
) -> (
    std::net::SocketAddr,
    Arc<std::sync::Mutex<Option<FpmCapture>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let capture: Arc<std::sync::Mutex<Option<FpmCapture>>> = Arc::new(Mutex::new(None));
    let cap = capture.clone();
    let h = std::thread::spawn(move || {
        let (mut stream, _) = match listener.accept() {
            Ok(v) => v,
            Err(_) => return,
        };
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        if close_silent {
            drop(stream);
            return;
        }
        let mut params_blob: Vec<u8> = Vec::new();
        let mut body: Vec<u8> = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 65536];
        let mut done = false;
        while !done {
            let n = match stream.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&tmp[..n]);
            // consume complete records (header → content → padding)
            loop {
                if buf.len() < 8 {
                    break;
                }
                let len = ((buf[4] as usize) << 8) | buf[5] as usize;
                let pad = buf[6] as usize;
                if buf.len() < 8 + len + pad {
                    break;
                }
                let rtype = buf[1];
                let payload = buf[8..8 + len].to_vec();
                buf.drain(..8 + len + pad);
                match rtype {
                    crate::fastcgi::FCGI_PARAMS => params_blob.extend_from_slice(&payload),
                    crate::fastcgi::FCGI_STDIN => {
                        if payload.is_empty() {
                            done = true; // the empty STDIN terminates the body
                        } else {
                            body.extend_from_slice(&payload);
                        }
                    }
                    _ => {}
                }
            }
        }
        *cap.lock().unwrap() = Some(FpmCapture {
            params: decode_params(&params_blob),
            body,
        });
        let _ = stream.write_all(&response);
        let _ = stream.flush();
        drop(stream);
    });
    (addr, capture, h)
}

fn fcgi_config_inner(
    target: String,
    root: PathBuf,
    params: Vec<(String, String)>,
    gzip_on: bool,
    split: Option<crate::config::CompiledRegex>,
    keep_conn: Option<bool>,
    sub: Option<crate::config::SubFilterOverride>,
) -> Arc<HttpConfig> {
    Arc::new(HttpConfig {
        sub_filter: sub.unwrap_or_default(),
        sendfile: None,
        proxy_intercept_errors: None,
        if_modified_since: Default::default(),
        servers: vec![ServerConfig {
            sub_filter: Default::default(),
            if_modified_since: None,
            listen: "127.0.0.1:0".parse().unwrap(),
            fastcgi: crate::config::FastcgiConf {
                pass: Some(target),
                params,
                split,
                index: None,
                timeouts: crate::config::FastcgiTimeoutOverride::default(),
                keep_conn,
            },
            server_name: vec![],
            default_server: false,
            root,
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
        }],
        access_log: None,
        log_formats: Vec::new(),
        error_pages: vec![],
        client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
        gzip: if gzip_on {
            crate::gzip::GzipConfig {
                enabled: true,
                min_length: 1,
                types: vec!["text/html".to_string()],
                ..Default::default()
            }
        } else {
            crate::gzip::GzipConfig::default()
        },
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
    })
}

/// One canned HTTP response (status line + headers + blank line +
/// body) as a single responder STDOUT record.
fn canned(status_line: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut stream = format!("{}\r\n", status_line).into_bytes();
    for h in headers {
        stream.extend_from_slice(format!("{}\r\n", h).as_bytes());
    }
    stream.extend_from_slice(b"\r\n");
    stream.extend_from_slice(body);
    fpm_response(&[&stream])
}

// ---- HTTP/2 e2e (driven by curl --http2; Linux curl + nghttp2) ----

fn curl_h2(args: &[&str], url: &str) -> String {
    let out = std::process::Command::new("curl")
        .arg("-s")
        .args(["--max-time", "10"])
        .args(args)
        .arg(url)
        .output()
        .expect("curl 不可用（Linux 环境）");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

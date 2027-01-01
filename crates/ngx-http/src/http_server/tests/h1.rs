//! HTTP/1.x request-handling tests: protocol semantics, keepalive,
//! pipelining, request bodies and chunked-request decoding.
use super::*;
use std::fs;
use std::io::{BufReader, Read};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

/// Read until EOF (HTTP/0.9 and Connection: close scenarios).
fn read_to_eof(mut r: BufReader<TcpStream>) -> Vec<u8> {
    let mut out = Vec::new();
    r.read_to_end(&mut out).unwrap();
    out
}

#[test]
fn head_empty_body_with_length() {
    let root = test_root("head");
    let (jh, handle, addr) = spawn(&root);

    let mut s = connect(addr);
    s.write_all(b"HEAD /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    // HEAD: reading the status line + headers completes (Content-Length declares the size but no body bytes)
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

    // two sequential requests on one connection (1.1 default keep-alive)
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

    // the server should close the connection: subsequent reads get EOF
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
    // 1.1 request without a Host header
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

    // HTTP/0.9: no version string, no headers; the response is body only, then close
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

    // %2e%2e decodes to ".." and crosses the root → DotDotOverflow → 400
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

    // CL>0 body discard supported; POST → 405 (method validation, cf.
    // the static module POST rejection; CL validation passes first — status-code order)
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
fn chunked_te_accepted_invalid_te_501() {
    // TE: chunked passed (received in the body phase); static + POST →
    // method-validation 405 (cf. semantic validation preceding handler dispatch). Illegal TE still 501.
    let root = test_root("chunked");
    let (jh, handle, addr) = spawn(&root);

    let mut s = connect(addr);
    s.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    assert_eq!(read_message(&mut r).status, 405);

    // illegal TE (non-chunked) → 501 (TE validation precedes the method decision)
    let mut s2 = connect(addr);
    s2.write_all(b"POST /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: gzip\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    assert_eq!(read_message(&mut r2).status, 501);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn split_request_across_writes() {
    // request across multiple TCP fragments (incremental parse pipeline end-to-end check)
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
    // multi-connection rotation: slab slot reuse and generation invalidation end-to-end check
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
        drop(s); // trigger the peer-close path (res==0)
    }
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- request body (discard) end-to-end ----

fn body_config(root: &Path, max_body: Option<u64>) -> Arc<HttpConfig> {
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
            error_pages: None,
            client_max_body_size: max_body,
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
        client_max_body_size: max_body.unwrap_or(crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE),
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

#[test]
fn body_discard_same_chunk() {
    // request line + header + body all in one chunk (consumed-offset distinction check)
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
    // header and body arriving across multiple reads (body phase accumulates across reads)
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
    // client_max_body_size 4: CL 10 → 413 + force close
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
    // after the body is read out, keepalive next request works (parse-pipeline reset check)
    let root = test_root("bodyka");
    let (jh, handle, addr) = spawn_config(body_config(&root, None));

    let mut s = connect(addr);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\nworld")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    assert_eq!(read_message(&mut r).status, 200);

    // second request on the same connection (no body)
    s.write_all(b"GET /index.html HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"<h1>index</h1>");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- HTTP/1.1 pipelining e2e (cf. ngx_http_keepalive_handler) ----

/// Two pipelined requests in one segment: request 1's trailing
/// bytes (request 2) are kept → response write completion +
/// keepalive transition re-feed → sequential double response.
#[test]
fn pipelined_requests_same_segment() {
    let root = test_root("pipe");
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    s.write_all(
        b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\nGET /index.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"hello world");
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.body, b"<h1>index</h1>");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// pipelining + CL body: request 1 (POST with body) and request
/// 2 batched in one segment — the body forwarded upstream is
/// exactly the CL bytes (no request-2 contamination); request 2
/// is served normally via re-feed (no proxy location → static
/// 404).
#[test]
fn pipelined_with_cl_body() {
    let (backend_addr, backend_rx) = spawn_backend(|req| {
        // forwarded upstream request: body exactly "payload" (CL truncation — without request 2's bytes)
        assert!(
            req.ends_with(b"payload"),
            "上游请求尾异常（body 污染）: {:?}",
            req
        );
        let s = String::from_utf8_lossy(req).into_owned();
        assert!(!s.contains("/static-x"), "请求 2 字节混入上游: {:?}", req);
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nU".to_vec()
    });
    let cfg = proxy_config(
        None,
        vec![(
            "/api/".to_string(),
            Some(pp("127.0.0.1", backend_addr.port(), None)),
        )],
    );
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    s.write_all(
        b"POST /api/x HTTP/1.1\r\nHost: t\r\nContent-Length: 7\r\n\r\npayloadGET /static-x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.body, b"U");
    // request 2 parsed via re-feed (static → root missing → 404)
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 404);
    let _ = backend_rx.recv().unwrap();
    handle.stop();
    jh.join().unwrap();
}

/// chunked request body + pipelining: bytes beyond the
/// terminating chunk = request 2, served normally via re-feed
/// (mirrors ngx_http_keepalive_handler; validates the surplus-
/// byte fix — the original implementation dropped them, hanging
/// request 2).
#[test]
fn pipelined_after_chunked_body() {
    let root = test_root("pipe-chunked");
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    s.write_all(
        b"GET /up HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\nGET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    // request 1: /up missing → 404 (chunked body discard semantics still run)
    let resp1 = read_message(&mut r);
    assert_eq!(resp1.status, 404);
    // request 2: bytes after the terminating chunk re-fed → served normally
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.body, b"hello world");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- chunked request body e2e ----

#[test]
fn chunked_request_static_discarded() {
    // TE: chunked request body (fragmented writes trigger the Continue path) → static discards
    let root = test_root("chunked_static");
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    s.flush().unwrap();
    // headers arrive first (Continue path), body later (completion path)
    s.write_all(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")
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
fn chunked_request_proxy_decoded_forwarded() {
    // proxy scenario: forwarded by CL after chunked decode (cf.
    // the proxy_request_buffering default-on semantics)
    let (backend_addr, backend_rx) = spawn_backend(|req| {
        let s = String::from_utf8_lossy(req).into_owned();
        assert!(s.contains("Content-Length: 10\r\n"), "期望解码后 CL: {}", s);
        assert!(!s.contains("transfer-encoding"), "TE 不透传: {}", s);
        assert!(s.ends_with("\r\n\r\nhelloworld"), "{}", s);
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
    });
    let cfg = proxy_config(Some(pp("127.0.0.1", backend_addr.port(), None)), vec![]);
    let (jh, handle, addr) = spawn_config(cfg);
    let mut s = connect(addr);
    s.write_all(
        b"POST /up HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n5\r\nworld\r\n0\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"ok");
    let _ = backend_rx.recv().unwrap();
    handle.stop();
    jh.join().unwrap();
}

#[test]
fn chunked_request_malformed_400() {
    let root = test_root("chunked_bad");
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    // first chunk size line illegal (non-hex)
    // first chunk size line illegal (non-hex); GET (method validation precedes the body phase)
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\nxyz\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 400);
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chunked_request_too_large_413() {
    // client_max_body_size exceeded (approximated by raw accumulated length)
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
            client_max_body_size: Some(4),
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
    // decoded total 10 bytes > limit 4 → 413 (the limit applies to
    // the decoded body, cf. the nginx per-chunk check); GET (method
    // validation precedes the body phase)
    s.write_all(
        b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\na\r\n0123456789\r\n0\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 413);
    handle.stop();
    jh.join().unwrap();
}

#[test]
fn chunked_request_at_limit_ok() {
    // decoded total exactly filling client_max_body_size (default
    // 1m) is accepted — the raw chunk-framed buffer runs past the
    // limit by the framing overhead, which must not count (cf. the
    // nginx per-chunk decoded check; the raw-based accounting once
    // rejected this shape with 413)
    let root = test_root("chunked-limit");
    let config = test_config(&root);
    let (jh, handle, addr) = spawn_config(config);
    let mut body = Vec::new();
    let unit = 65536usize; // 16 chunks of 64KiB → decoded exactly 1MiB
    for _ in 0..(1048576 / unit) {
        body.extend_from_slice(format!("{:x}\r\n", unit).as_bytes());
        body.extend_from_slice(&vec![b'z'; unit]);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\n\r\n");
    let mut s = connect(addr);
    let mut req =
        b"GET /x HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            .to_vec();
    req.extend_from_slice(&body);
    s.write_all(&req).unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_ne!(
        resp.status, 413,
        "decoded == limit must pass the body phase"
    );
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

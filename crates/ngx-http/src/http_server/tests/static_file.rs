//! Static-serving tests: index/404, redirects, conditional
//! requests, ranges, streaming integrity, etag and the splice
//! path.
use super::*;
use crate::http_server::file_io::SYNC_FILE_MAX;
use crate::http_server::HttpServer;
use std::fs;
use std::io::{BufReader, Read};
use std::net::TcpStream;
use std::time::UNIX_EPOCH;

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

    // directory → index.html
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

// ---- static enhancements end-to-end ----

#[test]
fn dir_redirect_301_end_to_end() {
    let root = test_root("e2e301");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub").join("index.html"), b"idx").unwrap();
    let (jh, handle, addr) = spawn(&root);

    // /sub (no trailing slash) → 301 + Location: /sub/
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

    // fetch hello.txt's mtime → If-Modified-Since (exact semantics → 304)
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
    // 304 without Content-Length (cf. clear_content_length)
    assert!(!headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("content-length")));
    // Last-Modified kept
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

    // hello.txt = "hello world" (11 bytes); bytes=0-4 → "hello"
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

/// Synchronous fast path: bodies ≤ SYNC_FILE_MAX are delivered inline
/// within the request cycle (one write wave); boundary +1 falls back to
/// the async streaming path. Content / CL / keep-alive reuse must be
/// identical on both sides.
#[test]
fn sync_fastpath_small_file_boundary() {
    let root = test_root("sync-fast");
    let small: Vec<u8> = (0..SYNC_FILE_MAX as u32).map(|i| (i % 251) as u8).collect();
    fs::write(root.join("small.bin"), &small).unwrap();
    let mut big = small.clone();
    big.push(99); // SYNC_FILE_MAX + 1 → streaming path
    fs::write(root.join("big.bin"), &big).unwrap();
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);

    // small file (sync fast path): full body, keep-alive connection kept open
    s.write_all(b"GET /small.bin HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body.len(), SYNC_FILE_MAX as usize);
    assert_eq!(resp.body, small, "小文件快路径内容应完整有序");
    assert_eq!(
        resp.header("Content-Length"),
        Some(SYNC_FILE_MAX.to_string()).as_deref()
    );

    // keep-alive reuse after a sync-path response, then boundary +1 (streaming)
    s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body.len(), big.len());
    assert_eq!(resp.body, big, "边界+1 流式内容应完整有序");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Mid-offset Range on a small file goes through the sync fast path
/// (offset read): 206 + exact sub-slice + CL.
#[test]
fn sync_fastpath_small_file_range_offset() {
    let root = test_root("sync-fast-range");
    fs::write(root.join("data.txt"), b"0123456789").unwrap();
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    s.write_all(
        b"GET /data.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=2-5\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 206);
    assert_eq!(resp.body, b"2345");
    assert_eq!(resp.header("Content-Range"), Some("bytes 2-5/10"));
    assert_eq!(resp.header("Content-Length"), Some("4"));
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Multi-range Range → 206 multipart/byteranges e2e (mirrors
/// ngx_http_range_multipart_header/body)
#[test]
fn range_multi_multipart_end_to_end() {
    let root = test_root("e2e206multi");
    let (jh, handle, addr) = spawn(&root);

    // hello.txt = "hello world" (11 bytes); bytes=0-4,6-10
    let mut s = connect(addr);
    s.write_all(
        b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=0-4,6-10\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 206);
    let ct = resp.header("Content-Type").expect("Content-Type");
    assert!(ct.starts_with("multipart/byteranges; boundary="), "{}", ct);
    let boundary = ct.rsplit('=').next().unwrap();
    let expected = format!(
        "\r\n--{b}\r\nContent-Type: text/plain\r\nContent-Range: bytes 0-4/11\r\n\r\nhello\r\n--{b}\r\nContent-Type: text/plain\r\nContent-Range: bytes 6-10/11\r\n\r\nworld\r\n--{b}--\r\n",
        b = boundary
    );
    assert_eq!(String::from_utf8_lossy(&resp.body), expected);
    assert_eq!(
        resp.header("Content-Length"),
        Some(expected.len().to_string()).as_deref()
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn streamed_large_file_integrity() {
    let root = test_root("stream-big");
    // 1 MiB recognizable content (chunk-order check: each 4KiB segment's first byte = segment number)
    let big: Vec<u8> = (0..(1024 * 1024)).map(|i| (i / 4096) as u8).collect();
    fs::write(root.join("big.bin"), &big).unwrap();
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body.len(), big.len());
    assert_eq!(resp.body, big, "分块流式内容应完整有序");
    // keepalive: second request on the same connection (connection reused after streaming completes)
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let resp2 = read_message(&mut r);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.body, b"hello world");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// HEAD on a streamed file: headers only (CL = planned length;
/// no body).
#[test]
fn head_streamed_file_headers_only() {
    let root = test_root("stream-head");
    fs::write(root.join("data.bin"), vec![7u8; 5000]).unwrap();
    let (jh, handle, addr) = spawn(&root);
    let mut s = connect(addr);
    s.write_all(b"HEAD /data.bin HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let (status, headers) = read_head(&mut r);
    assert_eq!(status, 200);
    let cl: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .expect("CL 头");
    assert_eq!(cl, 5000);
    // EOF (no body)
    let mut byte = [0u8; 1];
    assert_eq!(r.read(&mut byte).unwrap(), 0, "HEAD 响应不应有 body");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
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

    // etag on → response carries ETag
    let mut s = connect(addr);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    let etag = resp.header("etag").expect("ETag 头").to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'));

    // If-None-Match match → 304 (new connection: the first request's Connection: close
    // already made the server close after writing)
    drop(r);
    drop(s);
    let mut s2 = connect(addr);
    s2.write_all(
        format!(
            "GET /hello.txt HTTP/1.1\r\nHost: t\r\nIf-None-Match: {}\r\nConnection: close\r\n\r\n",
            etag
        )
        .as_bytes(),
    )
    .unwrap();
    let mut r2 = BufReader::new(s2);
    let (status, _) = read_head(&mut r2);
    assert_eq!(status, 304);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// h1 static file under socket-buffer pressure — the same mechanism
/// on the Writing-state response path (the streaming file source
/// commits each chunk through commit_write → register_write).
#[test]
fn h1_static_completes_under_socket_pressure() {
    const BODY: usize = 600_000;
    let dir = test_root("pressure-static");
    let big: Vec<u8> = (0..BODY).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join("big.bin"), &big).unwrap();
    let cfg = test_config(&dir);
    let (jh, handle, addr) = spawn_config(cfg);

    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    // hold the read side: the file source pushes chunks into the
    // socket buffer untouched
    std::thread::sleep(Duration::from_millis(500));
    let buf = drain_to(&s, Duration::from_millis(1500), Duration::from_secs(20));
    handle.stop();
    jh.join().unwrap();
    let sep = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("h1 静态压力测试：响应头应完整到达");
    let head = String::from_utf8_lossy(&buf[..sep]).into_owned();
    let body = &buf[sep + 4..];
    assert!(
        head.contains("200"),
        "h1 静态压力测试：状态应为 200: {}",
        head
    );
    assert!(
        head.contains(&BODY.to_string()),
        "h1 静态压力测试：Content-Length 应为 {}",
        BODY
    );
    assert_eq!(
        body.len(),
        BODY,
        "h1 静态压力测试：body 应完整（写被丢弃则短收）"
    );
    assert_eq!(body, &big[..], "h1 静态压力测试：body 内容不一致");
    let _ = std::fs::remove_dir_all(&dir);
}

/// sendfile zero-copy (mirrors ngx_http_core_module's sendfile
/// directive + the Linux splice chain): sendfile on → static
/// files delivered via io_uring splice (byte-exact + exact Range
/// 206); when gzip applies the paths are mutually exclusive —
/// compression falls back to the copy path (a copy is
/// required).
#[test]
fn sendfile_splice_end_to_end() {
    let root = test_root("sendfile");
    let original: Vec<u8> = b"splice-me-0123456789"
        .iter()
        .copied()
        .cycle()
        .take(102400)
        .collect();
    fs::write(root.join("big.txt"), &original).unwrap();

    let config = Arc::new(HttpConfig {
        sub_filter: Default::default(),
        if_modified_since: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        servers: vec![ServerConfig {
            sub_filter: Default::default(),
            if_modified_since: None,
            sendfile: Some(true),
            proxy_intercept_errors: None,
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
            client_max_body_size: None,
            gzip: crate::config::GzipOverride {
                enabled: Some(true),
                types: Some(vec!["text/plain".into()]),
                ..Default::default()
            },
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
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

    // no AE → not compressed → splice path: byte-exact
    let mut s = connect(addr);
    s.write_all(b"GET /big.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, original, "splice 交付字节不一致");

    // Range → 206 splice (lseek start) exact
    let mut s2 = connect(addr);
    s2.write_all(
        b"GET /big.txt HTTP/1.1\r\nHost: t\r\nRange: bytes=100-199\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.status, 206);
    assert_eq!(resp2.body, &original[100..200], "splice Range 不一致");

    // AE gzip → gzip applies → mutually exclusive (compression path, not splice)
    let mut s3 = connect(addr);
    s3.write_all(
        b"GET /big.txt HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r3 = BufReader::new(s3);
    let resp3 = read_message(&mut r3);
    assert_eq!(resp3.header("Content-Encoding"), Some("gzip"));
    let mut dec = flate2::read::GzDecoder::new(&resp3.body[..]);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
    assert_eq!(out, original);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

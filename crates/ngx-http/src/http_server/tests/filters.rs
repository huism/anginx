//! Response-filter tests: gzip, sub_filter and concat over static
//! responses.
use super::*;
use crate::config::{LocationConfig, LocationKind};
use std::fs;
use std::io::BufReader;
use std::path::Path;

// ---- gzip end-to-end ----

#[test]
fn gzip_end_to_end() {
    let root = test_root("gzip");
    // 200 bytes of compressible content (>= default min_length 20; text/html hits
    // the default gzip_types)
    let original: Vec<u8> = std::iter::repeat_n(b'a', 200).collect();
    fs::write(root.join("page.html"), &original).unwrap();

    let config = Arc::new(HttpConfig {
        sub_filter: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        if_modified_since: Default::default(),
        servers: vec![ServerConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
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
            client_max_body_size: None,
            gzip: crate::config::GzipOverride {
                enabled: Some(true),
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

    // Accept-Encoding: gzip → Content-Encoding: gzip + compressed body
    let mut s = connect(addr);
    s.write_all(
        b"GET /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
    assert!(resp.body.len() < original.len(), "重复内容应显著压缩");
    // decompression verification
    let mut dec = flate2::read::GzDecoder::new(&resp.body[..]);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
    assert_eq!(out, original);
    // cf. the gzip chain: CL cleared → Transfer-Encoding: chunked
    // (streaming compression length unpredictable)
    assert_eq!(resp.header("Transfer-Encoding"), Some("chunked"));
    assert_eq!(resp.header("Content-Length"), None);

    // no Accept-Encoding → not compressed
    let mut s2 = connect(addr);
    s2.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.header("Content-Encoding"), None);
    assert_eq!(resp2.body, original);

    // HEAD + AE gzip → not compressed (no-body semantics), CL = original length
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

/// Multi-chunk streaming compression (mirrors the gzip filter
/// chunk chain): a file > READ_BUF_CAP → the read loop feeds the
/// encoder in multiple chunks (cross-chunk zlib state + chunked
/// framing concatenation); 206 Range requests are not compressed
/// (mirrors the vendor status set {200,403,404}).
#[test]
fn gzip_multi_chunk_and_206_skip() {
    let root = test_root("gzip-multi");
    // 100KB repeated content (> 8KB read buffer → multiple chunks)
    let original: Vec<u8> = b"abcdefgh".iter().copied().cycle().take(102400).collect();
    fs::write(root.join("big.html"), &original).unwrap();

    let config = Arc::new(HttpConfig {
        sub_filter: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        if_modified_since: Default::default(),
        servers: vec![ServerConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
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
            client_max_body_size: None,
            gzip: crate::config::GzipOverride {
                enabled: Some(true),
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

    // full GET + AE → chunked streaming compression
    let mut s = connect(addr);
    s.write_all(
        b"GET /big.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
    assert!(
        resp.body.len() < 1024,
        "重复内容应压缩到极小: {}",
        resp.body.len()
    );
    let mut dec = flate2::read::GzDecoder::new(&resp.body[..]);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
    assert_eq!(out, original);

    // Range request → 206 not compressed (cf. the vendor status set)
    let mut s2 = connect(addr);
    s2.write_all(b"GET /big.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nRange: bytes=0-99\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.status, 206);
    assert_eq!(resp2.header("Content-Encoding"), None);
    assert_eq!(resp2.body.len(), 100);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// gzip_vary (mirrors ngx_http_header_filter's r->gzip_vary +
/// clcf->gzip_vary): directive on → compressed responses append
/// Vary: Accept-Encoding; uncompressed responses do not (mirrors
/// gzip_vary being set only when compression actually
/// happens).
#[test]
fn gzip_vary_end_to_end() {
    let root = test_root("gzipvary");
    let original: Vec<u8> = std::iter::repeat_n(b'q', 200).collect();
    fs::write(root.join("page.html"), &original).unwrap();

    let config = Arc::new(HttpConfig {
        sub_filter: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        if_modified_since: Default::default(),
        servers: vec![ServerConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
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
            client_max_body_size: None,
            gzip: crate::config::GzipOverride {
                enabled: Some(true),
                vary: Some(true),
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

    // compressed → Vary: Accept-Encoding
    let mut s = connect(addr);
    s.write_all(
        b"GET /page.html HTTP/1.1\r\nHost: t\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
    assert_eq!(resp.header("Vary"), Some("Accept-Encoding"));

    // uncompressed (no AE) → no Vary
    let mut s2 = connect(addr);
    s2.write_all(b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.header("Content-Encoding"), None);
    assert_eq!(resp2.header("Vary"), None);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// sub_filter e2e (mirrors ngx_http_sub_filter_module):
/// materialized replacement on streamed static files + CL
/// recomputation, once on/off semantics, types filtering
/// (default text/html — text/plain not replaced),
/// `sub_filter_types` explicit override, HEAD not replaced
/// (header_only — CL keeps the original length).
#[test]
fn sub_filter_end_to_end() {
    let root = test_root("subfilter");
    fs::write(root.join("page.html"), b"foo foo foo").unwrap();
    fs::write(root.join("plain.txt"), b"foo foo").unwrap();

    fn sf_server(root: &Path, sub_filter: crate::config::SubFilterOverride) -> ServerConfig {
        ServerConfig {
            sub_filter,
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
        }
    }
    let one = || Some(vec![("foo".to_string(), "foobar".to_string())]);

    // single-server instantiation + startup (4 scenarios, each on its own port)
    let serve = |ov: crate::config::SubFilterOverride| {
        let config = Arc::new(HttpConfig {
            sub_filter: Default::default(),

            if_modified_since: Default::default(),
            servers: vec![sf_server(&root, ov)],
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
        spawn_config(config)
    };
    let fetch = |addr: SocketAddr, req: &[u8]| -> Resp {
        let mut s = connect(addr);
        s.write_all(req).unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r)
    };

    // A: once default on — only the first occurrence replaced (streaming file materialized + CL recomputed)
    let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
        subs: one(),
        ..Default::default()
    });
    let resp = fetch(
        addr,
        b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"foobar foo foo");
    assert_eq!(resp.header("Content-Length"), Some("14"));
    // HEAD: no replacement — CL keeps the original file length
    let mut s = connect(addr);
    s.write_all(b"HEAD /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let (status, headers) = read_head(&mut r);
    assert_eq!(status, 200);
    assert!(headers
        .iter()
        .any(|(n, v)| n.eq_ignore_ascii_case("content-length") && v == "11"));
    handle.stop();
    jh.join().unwrap();

    // B: once off — all occurrences replaced
    let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
        subs: one(),
        once: Some(false),
        ..Default::default()
    });
    let resp = fetch(
        addr,
        b"GET /page.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.body, b"foobar foobar foobar");
    assert_eq!(resp.header("Content-Length"), Some("20"));
    handle.stop();
    jh.join().unwrap();

    // C: default types (text/html) — text/plain not replaced
    let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
        subs: one(),
        ..Default::default()
    });
    let resp = fetch(
        addr,
        b"GET /plain.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.body, b"foo foo");
    handle.stop();
    jh.join().unwrap();

    // D: sub_filter_types explicit text/plain — replacement applies (once default on)
    let (jh, handle, addr) = serve(crate::config::SubFilterOverride {
        subs: one(),
        types: Some(vec!["text/plain".into()]),
        ..Default::default()
    });
    let resp = fetch(
        addr,
        b"GET /plain.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.body, b"foobar foo");
    handle.stop();
    jh.join().unwrap();

    let _ = fs::remove_dir_all(&root);
}

/// concat e2e (mirrors ngx_http_concat_module): multi-file
/// merged delivery (delimiter-separated), unique dedup, missing
/// file 404, and fallback to static serving (404) when concat
/// is off.
#[test]
fn concat_end_to_end() {
    let root = test_root("concat");
    fs::write(root.join("a.css"), b"body{color:red}").unwrap();
    fs::write(root.join("b.css"), b"body{margin:0}").unwrap();

    fn concat_config(root: &Path, concat: crate::config::ConcatOverride) -> Arc<HttpConfig> {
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
                locations: vec![LocationConfig {
                    concat,
                    sub_filter: Default::default(),
                    kind: LocationKind::Prefix,
                    fastcgi: Default::default(),
                    regex: None,
                    if_modified_since: None,
                    prefix: "/c".into(),
                    root: None,
                    index: None,
                    etag: None,
                    autoindex: None,
                    error_pages: None,
                    client_max_body_size: None,
                    alias: None,
                    try_files: None,
                    gzip: crate::config::GzipOverride::default(),
                    proxy_pass: None,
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
    let fetch = |addr: SocketAddr, req: &[u8]| -> Resp {
        let mut s = connect(addr);
        s.write_all(req).unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r)
    };

    // A: merged delivery (delimiter gap + Content-Type from the first file)
    let (jh, handle, addr) = spawn_config(concat_config(
        &root,
        crate::config::ConcatOverride {
            enabled: Some(true),
            files: Some(vec!["/a.css".into(), "/b.css".into()]),
            unique: None,
            delimiter: Some("--".into()),
        },
    ));
    let resp = fetch(
        addr,
        b"GET /c/anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"body{color:red}--body{margin:0}");
    assert_eq!(resp.header("Content-Type"), Some("text/css"));
    assert_eq!(resp.header("Content-Length"), Some("31"), "15 + 2 + 14");
    // Last-Modified present (latest mtime)
    assert!(resp.header("Last-Modified").is_some());
    handle.stop();
    jh.join().unwrap();

    // B: unique dedup (the same file merged only once)
    let (jh, handle, addr) = spawn_config(concat_config(
        &root,
        crate::config::ConcatOverride {
            enabled: Some(true),
            files: Some(vec!["/a.css".into(), "/a.css".into()]),
            unique: Some(true),
            delimiter: None,
        },
    ));
    let resp = fetch(
        addr,
        b"GET /c/x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.body, b"body{color:red}");
    handle.stop();
    jh.join().unwrap();

    // C: unique off → no dedup
    let (jh, handle, addr) = spawn_config(concat_config(
        &root,
        crate::config::ConcatOverride {
            enabled: Some(true),
            files: Some(vec!["/a.css".into(), "/a.css".into()]),
            unique: Some(false),
            delimiter: None,
        },
    ));
    let resp = fetch(
        addr,
        b"GET /c/x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.body, b"body{color:red}body{color:red}");
    handle.stop();
    jh.join().unwrap();

    // D: missing file → 404 (cf. subrequest failure failing the whole request)
    let (jh, handle, addr) = spawn_config(concat_config(
        &root,
        crate::config::ConcatOverride {
            enabled: Some(true),
            files: Some(vec!["/a.css".into(), "/missing.css".into()]),
            unique: None,
            delimiter: None,
        },
    ));
    let resp = fetch(
        addr,
        b"GET /c/x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 404);
    handle.stop();
    jh.join().unwrap();

    // E: concat off → falls back to static serving (/c/anything has no real file → 404)
    let (jh, handle, addr) = spawn_config(concat_config(
        &root,
        crate::config::ConcatOverride {
            enabled: None,
            files: Some(vec!["/a.css".into(), "/b.css".into()]),
            unique: None,
            delimiter: None,
        },
    ));
    let resp = fetch(
        addr,
        b"GET /c/anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 404);
    handle.stop();
    jh.join().unwrap();

    let _ = fs::remove_dir_all(&root);
}

//! Request-pipeline tests: error pages, access log, location
//! matching (alias/regex/prefix) and try_files.
use super::*;
use crate::config::{AccessLogConfig, LocationConfig, LocationKind};
use crate::http_server::HttpServer;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};

#[test]
fn access_log_combined_lines() {
    let root = test_root("accesslog");
    let log_path = root.join("access.log");
    let config = test_config_with_log(
        &root,
        Some(AccessLogConfig {
            path: log_path.clone(),
            format: "combined".to_string(),
        }),
    );
    let mut server = HttpServer::bind(config).unwrap();
    let addr = server.local_addr();
    let handle = server.handle();
    let jh = std::thread::spawn(move || {
        server.run().expect("server run failed");
    });

    // two requests (200 + 404), with referer/UA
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
    jh.join().unwrap(); // flush_log before run() exits

    let content = fs::read_to_string(&log_path).unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "日志行数: {:?}", lines);

    // first line: 200 + referer/UA + body_bytes=11
    let l0 = lines[0];
    assert!(l0.contains(r#""GET /hello.txt HTTP/1.1" 200 11"#), "{}", l0);
    assert!(l0.contains(r#""http://ref.example/""#), "{}", l0);
    assert!(l0.contains(r#""test-agent/1.0""#), "{}", l0);
    assert!(l0.starts_with("127.0.0.1 - - ["), "{}", l0);

    // second line: 404 + missing headers → "-"
    let l1 = lines[1];
    assert!(l1.contains(r#""GET /nope.txt HTTP/1.1" 404"#), "{}", l1);
    assert!(l1.contains(r#""-" "-""#), "{}", l1);

    let _ = fs::remove_dir_all(&root);
}

/// log_format custom format (mirrors ngx_http_log_module:
/// access_log resolves log_formats by name; unknown names fall
/// back to combined).
#[test]
fn access_log_custom_format() {
    let root = test_root("accesslog-custom");
    let log_path = root.join("custom.log");
    let mut config = test_config_with_log(
        &root,
        Some(AccessLogConfig {
            path: log_path.clone(),
            format: "custom".to_string(),
        }),
    );
    // inject a log_format definition (cf. the parse_log_format compile product)
    let cfg = Arc::get_mut(&mut config).unwrap();
    cfg.log_formats.push((
        "custom".to_string(),
        crate::access_log::parse_log_format(&[
            r#"$remote_addr $request_method $request_uri $status $body_bytes_sent"#.to_string(),
        ])
        .unwrap(),
    ));
    let mut server = HttpServer::bind(config).unwrap();
    let addr = server.local_addr();
    let handle = server.handle();
    let jh = std::thread::spawn(move || {
        server.run().expect("server run failed");
    });

    let mut s = connect(addr);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    assert_eq!(read_message(&mut r).status, 200);

    handle.stop();
    jh.join().unwrap();

    let content = fs::read_to_string(&log_path).unwrap();
    assert_eq!(content.trim(), "127.0.0.1 GET /hello.txt 200 11");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn access_log_unopenable_disabled() {
    // log path unopenable (directory missing) → warn and disable, the server serves normally
    let root = test_root("accesslog-bad");
    let config = test_config_with_log(
        &root,
        Some(AccessLogConfig {
            path: root.join("no-such-dir").join("access.log"),
            format: "combined".to_string(),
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
    // no "=" → keep the original error code (cf. err_status always overriding the handler status)
    assert_eq!(resp.status, 404);
    assert_eq!(resp.body, b"custom not found page");
    // target file extension infers Content-Type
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
    // external target → 302 (overwrite non-3xx default) + Location
    assert_eq!(resp.status, 302);
    assert_eq!(resp.header("Location"), Some("http://example.com/404"));

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn error_page_target_missing_falls_back_builtin() {
    // target itself 404 → built-in error page (recursion protection, cf. error_page=1)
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
    // built-in page carries the anginx signature (cf. the special_response format)
    assert!(String::from_utf8_lossy(&resp.body).contains("404 Not Found"));

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn error_page_parse_error_400() {
    // http-level error_page 400: parse errors (invalid method) also use the custom page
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

// ---- alias end-to-end ----

#[test]
fn alias_location_end_to_end() {
    let root = test_root("alias");
    let alias_dir = root.join("pic");
    fs::create_dir_all(&alias_dir).unwrap();
    fs::write(alias_dir.join("a.txt"), b"alias body").unwrap();
    fs::write(alias_dir.join("index.html"), b"alias index").unwrap();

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
            locations: vec![LocationConfig {
                concat: Default::default(),
                sub_filter: Default::default(),
                if_modified_since: None,
                kind: LocationKind::Prefix,
                fastcgi: Default::default(),
                regex: None,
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

    // /images/a.txt → a.txt inside the alias directory (prefix replacement)
    let mut s = connect(addr);
    s.write_all(b"GET /images/a.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"alias body");

    // /images/ (directory) → alias-directory index (inheriting the server-level index)
    let mut s2 = connect(addr);
    s2.write_all(b"GET /images/ HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.body, b"alias index");

    // outside the location → root path (cf. the root/alias dual-path dispatch)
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

/// Regex location + alias capture variables (mirrors
/// ngx_http_sub_variables: `location ~ ^/img/(.+)$ { alias
/// /picdir/$1; }` — $1 substitution; the alias is the whole
/// expansion result with no prefix stripping).
#[test]
fn regex_alias_capture_variable() {
    let root = test_root("regrx_alias");
    let picdir = root.join("picdir");
    fs::create_dir_all(picdir.join("sub")).unwrap();
    fs::write(picdir.join("sub").join("a.txt"), b"CAPTURED").unwrap();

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
            locations: vec![LocationConfig {
                concat: Default::default(),
                sub_filter: Default::default(),
                if_modified_since: None,
                kind: LocationKind::Regex,
                fastcgi: Default::default(),
                regex: Some(crate::config::compile_regex(r"^/img/(.+)$", false).unwrap()),
                prefix: r"^/img/(.+)$".into(),
                root: None,
                index: None,
                etag: None,
                autoindex: None,
                error_pages: None,
                client_max_body_size: None,
                // $1 capture variable (PathBuf carries the template text)
                alias: Some(PathBuf::from(format!("{}/$1", picdir.display()))),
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

    // /img/sub/a.txt → $1 = "sub/a.txt" → picdir/sub/a.txt
    let mut s = connect(addr);
    s.write_all(b"GET /img/sub/a.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"CAPTURED");

    // miss file → 404 (the capture-expanded path does not exist)
    let mut s2 = connect(addr);
    s2.write_all(b"GET /img/nope.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    assert_eq!(read_message(&mut r2).status, 404);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- location regex/exact end-to-end (cf. the find_location selection algorithm) ----

#[test]
fn regex_and_exact_location_end_to_end() {
    let root = test_root("regrx");
    let rroot = root.join("rroot");
    let eroot = root.join("eroot");
    fs::create_dir_all(&rroot).unwrap();
    fs::create_dir_all(&eroot).unwrap();
    // root semantics: file = root + full uri (prefix stripping belongs to alias) —
    // /r/hello.txt via the regex location (root=rroot) → rroot/r/hello.txt
    fs::create_dir_all(rroot.join("r")).unwrap();
    fs::write(rroot.join("r").join("hello.txt"), b"regex body").unwrap();
    fs::write(eroot.join("exact.txt"), b"exact body").unwrap();

    let mk_loc = |kind: LocationKind,
                  prefix: &str,
                  rx: Option<crate::config::CompiledRegex>,
                  rt: Option<PathBuf>| {
        LocationConfig {
            concat: Default::default(),
            sub_filter: Default::default(),
            kind,
            fastcgi: Default::default(),
            regex: rx,
            if_modified_since: None,
            prefix: prefix.into(),
            root: rt,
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
        }
    };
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
            locations: vec![
                mk_loc(LocationKind::Prefix, "/", None, None),
                mk_loc(
                    LocationKind::Regex,
                    r"^/r/",
                    Some(crate::config::compile_regex(r"^/r/", false).unwrap()),
                    Some(rroot.clone()),
                ),
                mk_loc(LocationKind::Exact, "/exact.txt", None, Some(eroot.clone())),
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

    let get = |path: &str| {
        let mut s = connect(addr);
        s.write_all(
            format!(
                "GET {} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
                path
            )
            .as_bytes(),
        )
        .unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r)
    };

    // prefix "/" (no more specific match) → server root
    let resp = get("/hello.txt");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello world");
    // regex ^/r/ beats prefix "/" → rroot
    let resp = get("/r/hello.txt");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"regex body");
    // exact = /exact.txt wins immediately → eroot
    let resp = get("/exact.txt");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"exact body");
    // regex hit but file missing → 404 (inside rroot)
    let resp = get("/r/none.txt");
    assert_eq!(resp.status, 404);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn prefer_prefix_beats_regex_end_to_end() {
    let root = test_root("privrx");
    let rt = root.join("rt");
    let pt = root.join("pt");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(&pt).unwrap();
    fs::write(rt.join("other.txt"), b"regex other").unwrap();
    // root + full uri: /priv/a.txt via the ^~ location (root=pt) → pt/priv/a.txt
    fs::create_dir_all(pt.join("priv")).unwrap();
    fs::write(pt.join("priv").join("a.txt"), b"prefer body").unwrap();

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
            locations: vec![
                LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::Regex,
                    fastcgi: Default::default(),
                    regex: Some(crate::config::compile_regex(r"\.txt$", false).unwrap()),
                    if_modified_since: None,
                    prefix: r"\.txt$".into(),
                    root: Some(rt.clone()),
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
                },
                LocationConfig {
                    concat: Default::default(),
                    sub_filter: Default::default(),
                    kind: LocationKind::PreferPrefix,
                    fastcgi: Default::default(),
                    regex: None,
                    if_modified_since: None,
                    prefix: "/priv/".into(),
                    root: Some(pt.clone()),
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
                },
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

    let get = |path: &str| {
        let mut s = connect(addr);
        s.write_all(
            format!(
                "GET {} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
                path
            )
            .as_bytes(),
        )
        .unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r)
    };

    // ^~ /priv/ skips regex (cf. noregex) → pt
    let resp = get("/priv/a.txt");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"prefer body");
    // no ^~ prefix hit → regex \.txt$ → rt
    let resp = get("/other.txt");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"regex other");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- try_files end-to-end ----

fn try_files_config(root: &Path, tf: Vec<String>) -> Arc<HttpConfig> {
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
                concat: Default::default(),
                sub_filter: Default::default(),
                if_modified_since: None,
                kind: LocationKind::Prefix,
                fastcgi: Default::default(),
                regex: None,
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

    // $uri hit: /hello.txt
    let mut s = connect(addr);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello world");

    // $uri/ hit: /subdir (directory) → directory handling → index
    let mut s2 = connect(addr);
    s2.write_all(b"GET /subdir HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.body, b"idx");

    // last-position fallback: /missing → internal redirect /index.html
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

    // $uri hit → 200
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

/// try_files edges: literal relative-path arguments participate
/// in stat (mirrors the handler loop's non-`$uri` branch) + a
/// missing named location → 500 (mirrors ngx_http_named_location
/// "could not find").
#[test]
fn try_files_literal_and_missing_named() {
    let root = test_root("tryfiles-edge");

    // literal path first-position hit (non-$uri forms participate in stat)
    let config = try_files_config(&root, vec!["/hello.txt".into(), "=404".into()]);
    let (jh, handle, addr) = spawn_config(config);
    let mut s = connect(addr);
    s.write_all(b"GET /anything HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello world");
    handle.stop();
    jh.join().unwrap();

    // named location missing → 500
    let config = try_files_config(&root, vec!["$uri".into(), "@nope".into()]);
    let (jh, handle, addr) = spawn_config(config);
    let mut s2 = connect(addr);
    s2.write_all(b"GET /missing HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    assert_eq!(read_message(&mut r2).status, 500);
    handle.stop();
    jh.join().unwrap();

    let _ = fs::remove_dir_all(&root);
}

/// Named-location e2e (mirrors ngx_http_named_location: keep
/// the original URI, swap loc_conf): try_files @fallback and
/// error_page 404 @notfound both serve the original request URI
/// from the named location's root.
#[test]
fn named_location_try_files_and_error_page() {
    let root = test_root("named_loc");
    let fb = root.join("fb");
    let nf = root.join("nf");
    fs::create_dir_all(&fb).unwrap();
    fs::create_dir_all(&nf).unwrap();
    fs::write(fb.join("x"), b"FALLBACK").unwrap();
    fs::write(nf.join("missing.html"), b"NF-PAGE").unwrap();

    let loc = |kind: LocationKind,
               prefix: &str,
               root: Option<&Path>,
               try_files: Option<Vec<String>>| LocationConfig {
        concat: Default::default(),
        sub_filter: Default::default(),
        kind,
        fastcgi: Default::default(),
        regex: None,
        if_modified_since: None,
        prefix: prefix.into(),
        root: root.map(|p| p.to_path_buf()),
        index: None,
        etag: None,
        autoindex: None,
        error_pages: None,
        client_max_body_size: None,
        alias: None,
        try_files,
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
    };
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
            locations: vec![
                loc(
                    LocationKind::Prefix,
                    "/",
                    None,
                    Some(vec!["$uri".into(), "@fallback".into()]),
                ),
                loc(LocationKind::Named, "fallback", Some(&fb), None),
                loc(LocationKind::Named, "notfound", Some(&nf), None),
            ],
            etag: false,
            autoindex: false,
            error_pages: Some(vec![ErrorPageConfig {
                codes: vec![404],
                overwrite: None,
                target: "@notfound".into(),
            }]),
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

    // try_files @fallback: /x main-root miss → named-loc root serves the original URI
    let mut s = connect(addr);
    s.write_all(b"GET /x HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s);
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"FALLBACK");

    // error_page 404 @notfound: /missing.html → try_files fallback 404
    // → named loc serves the original URI (status 404 always overrides)
    let mut s2 = connect(addr);
    s2.write_all(b"GET /missing.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut r2 = BufReader::new(s2);
    let resp2 = read_message(&mut r2);
    assert_eq!(resp2.status, 404);
    assert_eq!(resp2.body, b"NF-PAGE");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

//! Server-topology tests: virtual-host routing, multi-listener
//! binding and listener-group scoping.
use super::*;
use crate::http_server::HttpServer;
use std::fs;
use std::io::BufReader;
use std::path::Path;

/// Per-listener default-server selection (mirrors ngx_http.c
/// 1305-1317's default_server flag): the flag outranks
/// declaration order; no flag → first declared; :0 ephemeral
/// listeners are independent.
#[test]
fn default_server_idx_flag_preference() {
    fn sc(listen: &str, flagged: bool) -> crate::config::ServerConfig {
        crate::config::ServerConfig {
            listen: listen.parse().unwrap(),
            fastcgi: Default::default(),
            server_name: vec![],
            default_server: flagged,
            root: Default::default(),
            index: vec![],
            locations: vec![],
            etag: false,
            if_modified_since: Default::default(),
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: Default::default(),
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
            sub_filter: Default::default(),
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        }
    }
    // no flag → first in declaration order
    let servers = vec![
        sc("127.0.0.1:80", false),
        sc("127.0.0.1:80", false),
        sc("127.0.0.2:80", false),
    ];
    assert_eq!(compute_default_server_idx(&servers), vec![0, 2]);
    // flagged server (second declaration) replaces the declaration-order default
    let servers = vec![
        sc("127.0.0.1:80", false),
        sc("127.0.0.1:80", true),
        sc("127.0.0.2:80", false),
    ];
    assert_eq!(compute_default_server_idx(&servers), vec![1, 2]);
    // flag on the first declaration → unchanged
    let servers = vec![sc("127.0.0.1:80", true), sc("127.0.0.1:80", false)];
    assert_eq!(compute_default_server_idx(&servers), vec![0]);
    // :0 ephemeral → independent slot per declaration
    let servers = vec![sc("127.0.0.1:0", false), sc("127.0.0.1:0", true)];
    assert_eq!(compute_default_server_idx(&servers), vec![0, 1]);
}

/// Listener-group computation (the bind dedup rule shared with
/// compute_default_server_idx: `:0` declarations are independent;
/// equal non-zero addresses share one slot — group order aligns
/// with the listener order).
#[test]
fn listener_groups_follow_bind_dedup_rule() {
    fn sc(listen: &str) -> crate::config::ServerConfig {
        crate::config::ServerConfig {
            listen: listen.parse().unwrap(),
            fastcgi: Default::default(),
            server_name: vec![],
            default_server: false,
            root: Default::default(),
            index: vec![],
            locations: vec![],
            etag: false,
            if_modified_since: Default::default(),
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: Default::default(),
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
            sub_filter: Default::default(),
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        }
    }
    let servers = vec![
        sc("127.0.0.1:0"),
        sc("127.0.0.1:8080"),
        sc("127.0.0.1:8080"),
        sc("127.0.0.2:8080"),
        sc("127.0.0.1:0"),
        sc("127.0.0.1:8080"),
    ];
    assert_eq!(
        compute_listener_groups(&servers),
        vec![vec![0], vec![1, 2, 5], vec![3], vec![4]]
    );
}

/// server_name Host-routing e2e (mirrors
/// ngx_http_find_virtual_server): exact hit / leading wildcard /
/// default server (the first one). Single-listener sharing
/// (multi-listener scenarios are covered by the dedicated test
/// below).
#[test]
fn server_name_host_routing() {
    let root_a = test_root("srv_exact");
    let root_w = test_root("srv_wild");
    let root_d = test_root("srv_default");
    fs::write(root_a.join("who.txt"), b"EXACT").unwrap();
    fs::write(root_w.join("who.txt"), b"WILD").unwrap();
    fs::write(root_d.join("who.txt"), b"DEFAULT").unwrap();
    // shared listener: every server declares the pre-bound address —
    // one listener group (a `:0` declaration per server would split
    // them onto independent listeners)
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.addr;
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
    // default server = first (no server_name)
    let config = Arc::new(HttpConfig {
        sub_filter: Default::default(),

        if_modified_since: Default::default(),
        servers: vec![
            srv(&[], &root_d),
            srv(&["exact.test"], &root_a),
            srv(&["*.wild.test"], &root_w),
        ],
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

    let get = |host: &str| -> Vec<u8> {
        let mut s = connect(addr);
        let req = format!("GET /who.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r).body
    };

    assert_eq!(get("exact.test"), b"EXACT", "精确命中");
    assert_eq!(get("EXACT.TEST"), b"EXACT", "大小写不敏感");
    assert_eq!(get("x.wild.test"), b"WILD", "前导通配子域");
    assert_eq!(get("wild.test"), b"WILD", "前导通配本体");
    assert_eq!(get("other.test"), b"DEFAULT", "未匹配 → 默认 server");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root_a);
    let _ = fs::remove_dir_all(&root_w);
    let _ = fs::remove_dir_all(&root_d);
}

/// Multi-listener e2e (mirrors the ngx_open_listening_sockets
/// array): two distinct listen addresses each serve their own
/// server root; same-address servers are deduplicated onto a
/// shared socket (Host routing distinguishes them — previous
/// test).
#[test]
fn multi_listener_bind_and_serve() {
    let root_a = test_root("ml_a");
    let root_b = test_root("ml_b");
    fs::write(root_a.join("who.txt"), b"A").unwrap();
    fs::write(root_b.join("who.txt"), b"B").unwrap();
    let srv = |root: &Path| ServerConfig {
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
        servers: vec![srv(&root_a), srv(&root_b)],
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
    assert_eq!(addrs.len(), 2, "两个去重 listen 地址");
    assert_ne!(addrs[0], addrs[1]);
    let handle = server.handle();
    let jh = std::thread::spawn(move || {
        server.run().expect("server run failed");
    });
    for (addr, expect) in [(addrs[0], b"A"), (addrs[1], b"B")] {
        let mut s = connect(addr);
        s.write_all(b"GET /who.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let resp = read_message(&mut r);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, expect, "listener {:?} root 错误", addr);
    }
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root_a);
    let _ = fs::remove_dir_all(&root_b);
}

/// Cross-listener Host matching is scoped (cf. ngx_http_find_virtual_server
/// searching `hc->addr_conf->virtual_names`): a Host naming another
/// listener's server must not capture this connection — it falls back
/// to this listener's default server.
#[test]
fn cross_listener_host_scoped() {
    let root_p = test_root("xhost_p");
    let root_q = test_root("xhost_q");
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

    let get = |addr: SocketAddr, host: &str| -> Vec<u8> {
        let mut s = connect(addr);
        let req = format!("GET /who.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r).body
    };

    // same listener: name routing works; miss → listener default
    assert_eq!(get(addrs[0], "p.host"), b"P-body", "同监听器 Host 路由");
    assert_eq!(get(addrs[0], "q.host"), b"P-body", "未匹配 → 监听器默认");
    // cross-listener: p.host names listener 0's server — listener 1
    // must not serve it (scoped virtual-name matching)
    assert_eq!(get(addrs[1], "p.host"), b"Q-body", "跨监听器 Host 不应劫持");
    assert_eq!(get(addrs[1], "x.test"), b"Q-body", "跨监听器未匹配 → 默认");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root_p);
    let _ = fs::remove_dir_all(&root_q);
}

/// Host with a port matches the named server (cf. ngx_http_validate_host's
/// colon truncation — browsers/curl send `Host: name:port` on every
/// non-default port).
#[test]
fn host_with_port_matches_named_server() {
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.addr;
    let root_p = test_root("hport_p");
    let root_q = test_root("hport_q");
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
    let get = |host: &str| -> Vec<u8> {
        let mut s = connect(addr);
        let req = format!("GET /who.txt HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut r = BufReader::new(s);
        read_message(&mut r).body
    };
    let with_port = format!("p.host:{}", addr.port());
    assert_eq!(get(&with_port), b"P-body", "带端口 Host 应匹配命名 server");
    assert_eq!(get("p.host"), b"P-body", "无端口 Host 同样匹配");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root_p);
    let _ = fs::remove_dir_all(&root_q);
}

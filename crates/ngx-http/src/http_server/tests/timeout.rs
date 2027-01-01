//! Timeout tests: keepalive idle, the client-header phase and the
//! deadline table.
use super::*;
use crate::http_server::deadline::{DeadlineKind, DeadlineTable};
use std::fs;
use std::io::BufReader;
use std::path::Path;

/// keepalive_timeout idle enforcement (mirrors
/// ngx_http_keepalive's idle timer): idle timeout after the
/// response → the server closes the connection (the client reads
/// EOF).
#[test]
fn keepalive_idle_timeout_closes() {
    let root = test_root("ka_timeout");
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
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: Some(Duration::from_secs(1)),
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

    // keep-alive request → response normal
    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    assert_eq!(read_message(&mut r).status, 200);

    // idle > 1s → server closes (EOF — cf. ngx_close_connection)
    let mut extra = [0u8; 1];
    assert_eq!(s.read(&mut extra).unwrap(), 0, "空闲超时后服务端应关闭连接");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// keepalive_timeout 0 → keepalive disabled (mirrors nginx: the
/// header filter sends Connection: close and the connection is
/// not reused after the response).
#[test]
fn keepalive_timeout_zero_disables_keepalive() {
    let root = test_root("ka_zero");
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
            gzip: crate::config::GzipOverride::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: Some(Duration::ZERO),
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
        keepalive_timeout: Some(Duration::ZERO),
        client_header_timeout: None,
        resolver: None,
        resolver_timeout: None,
        max_ranges: crate::config::DEFAULT_MAX_RANGES,
        next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
        next_upstream_tries: 0,
        next_upstream_timeout: std::time::Duration::ZERO,
    });
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("Connection"), Some("close"), "0 → 强制关闭");

    // connection closed after the response (EOF) — the second sequential request cannot reuse it
    let mut extra = [0u8; 1];
    assert_eq!(s.read(&mut extra).unwrap(), 0, "0 → 响应后关闭连接");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// Config with a server-level `client_header_timeout` (everything
/// else mirrors [`test_config`]).
fn test_config_ch(root: &Path, ch: Option<Duration>) -> Arc<HttpConfig> {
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
            client_header_timeout: ch,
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
    })
}

/// client_header_timeout — pre-first-request wait (no bytes ever
/// sent): the window expiry closes the connection silently, no
/// response (cf. ngx_http_wait_request_handler's timedout path →
/// ngx_http_close_connection).
#[test]
fn client_header_timeout_pre_request_closes() {
    let root = test_root("ch_pre");
    let config = test_config_ch(&root, Some(Duration::from_secs(1)));
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    let mut buf = [0u8; 1];
    assert_eq!(
        s.read(&mut buf).unwrap(),
        0,
        "首请求停滞超时应静默关闭连接（无响应字节）"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// client_header_timeout — partial request line (no CRLF yet): the
/// window expiry answers 408 then closes (cf.
/// ngx_http_process_request_line's timedout path →
/// ngx_http_close_request(r, NGX_HTTP_REQUEST_TIME_OUT)).
#[test]
fn client_header_timeout_partial_request_sends_408() {
    let root = test_root("ch_408");
    let config = test_config_ch(&root, Some(Duration::from_secs(1)));
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // partial request line → the parser waits for more bytes
    s.write_all(b"GET / HTT").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let resp = read_message(&mut r);
    assert_eq!(resp.status, 408, "请求行停滞超时应回 408");
    // 408 → Connection: close semantics: the conn closes after the response
    let mut extra = [0u8; 1];
    assert_eq!(s.read(&mut extra).unwrap(), 0, "408 后应关闭连接");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// client_header_timeout — request line complete, headers
/// incomplete (no terminating empty line): 408 (cf.
/// ngx_http_process_request_header's timedout path).
#[test]
fn client_header_timeout_partial_headers_sends_408() {
    let root = test_root("ch_408_hdr");
    let config = test_config_ch(&root, Some(Duration::from_secs(1)));
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    assert_eq!(read_message(&mut r).status, 408, "头部停滞超时应回 408");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// client_header_timeout — subsequent request on a keepalive conn:
/// the window cleared at the first request's completion; the new
/// cycle re-arms fresh at its first partial read (cf.
/// ngx_http_set_keepalive removing the keepalive timer +
/// ngx_http_read_request_header re-arming client_header_timeout).
#[test]
fn client_header_timeout_second_request_sends_408() {
    let root = test_root("ch_second");
    let config = test_config_ch(&root, Some(Duration::from_secs(1)));
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // first request → 200 (the window cleared at its completion)
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    assert_eq!(read_message(&mut r).status, 200);
    // second request partial → fresh window → expiry → 408
    s.write_all(b"GET / HTT").unwrap();
    assert_eq!(
        read_message(&mut r).status,
        408,
        "后续请求行停滞超时应回 408"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// client_header_timeout — h2 pre-first-request stall (preface
/// sent, no request frame ever): the window expiry sends
/// GOAWAY(PROTOCOL_ERROR) then closes (cf. ngx_http_v2_read_handler's
/// timedout path → ngx_http_finalize_connection(NGX_HTTP_V2_PROTOCOL_ERROR)).
#[test]
fn client_header_timeout_h2_preface_stall_goes_away() {
    let root = test_root("ch_h2");
    let config = test_config_ch(&root, Some(Duration::from_secs(1)));
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // h2c prior-knowledge preface → the conn enters h2 mode (the
    // server answers with its SETTINGS); then stall (no request)
    s.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").unwrap();

    // read frames until a GOAWAY shows up (SETTINGS first)
    let mut buf = Vec::new();
    let mut tmp = [0u8; 256];
    let mut goaway_code: Option<u32> = None;
    while goaway_code.is_none() {
        let n = s.read(&mut tmp).unwrap();
        assert!(n > 0, "h2 停滞应触发 GOAWAY 而非静默关闭");
        buf.extend_from_slice(&tmp[..n]);
        // scan the frame sequence: 9-byte header + payload
        let mut off = 0;
        while off + 9 <= buf.len() {
            let len = ((buf[off] as usize) << 16)
                | ((buf[off + 1] as usize) << 8)
                | (buf[off + 2] as usize);
            let ftype = buf[off + 3];
            if off + 9 + len > buf.len() {
                break;
            }
            if ftype == 0x07 && len >= 8 {
                goaway_code = Some(u32::from_be_bytes([
                    buf[off + 13],
                    buf[off + 14],
                    buf[off + 15],
                    buf[off + 16],
                ]));
                break;
            }
            off += 9 + len;
        }
    }
    assert_eq!(goaway_code, Some(0x1), "GOAWAY 错误码应为 PROTOCOL_ERROR");
    // after the GOAWAY the conn closes (EOF)
    let mut extra = [0u8; 1];
    assert_eq!(s.read(&mut extra).unwrap(), 0, "GOAWAY 后应关闭连接");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// client_header_timeout — the window ends at request-header
/// completion: the body phase is no longer gated by it (nginx's
/// client_body_timeout is a separate directive, not implemented
/// here — the body wait stays unbounded as before).
#[test]
fn client_header_timeout_body_phase_not_gated() {
    let root = test_root("ch_body");
    let config = test_config_ch(&root, Some(Duration::from_secs(1)));
    let (jh, handle, addr) = spawn_config(config);

    let mut s = connect(addr);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // headers complete (CL: 5) → the window cleared at Done
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\nContent-Length: 5\r\n\r\n")
        .unwrap();
    // body arrives well beyond the 1s window → the request still completes
    std::thread::sleep(Duration::from_millis(1500));
    s.write_all(b"12345").unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    assert_eq!(
        read_message(&mut r).status,
        200,
        "body 阶段不应受头部窗口约束"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---- DeadlineTable unit tests (heartbeat-driven timeout machinery —
// the pure-logic core behind the keepalive/proxy deadline arms) ----

#[test]
fn deadline_table_arm_then_expire() {
    let mut t = DeadlineTable::new();
    assert!(t.is_empty());
    // zero duration → expired at any subsequent now
    t.arm(7, Duration::ZERO, DeadlineKind::KaIdle);
    assert!(!t.is_empty());
    let expired = t.take_expired(Instant::now());
    assert_eq!(expired, vec![(7, DeadlineKind::KaIdle)]);
    assert!(t.is_empty());
    // a far-future deadline does not expire yet
    t.arm(8, Duration::from_secs(60), DeadlineKind::ProxyRead);
    assert!(t.take_expired(Instant::now()).is_empty());
}

#[test]
fn deadline_table_rearm_replaces_entry() {
    let mut t = DeadlineTable::new();
    // cf. ngx_add_timer re-arm semantics: the previous entry is replaced,
    // not accumulated (the bounded-table invariant)
    t.arm(3, Duration::ZERO, DeadlineKind::KaIdle);
    t.arm(3, Duration::from_secs(60), DeadlineKind::ProxySend);
    // past both windows only the re-armed deadline exists — an
    // accumulating scheme would also surface the zero-duration one
    assert_eq!(
        t.take_expired(Instant::now() + Duration::from_secs(120)),
        vec![(3, DeadlineKind::ProxySend)]
    );
    assert!(t.is_empty());
}

#[test]
fn deadline_table_purge_drops_entry() {
    let mut t = DeadlineTable::new();
    t.arm(5, Duration::ZERO, DeadlineKind::ProxyConnect);
    // cf. ngx_del_timer at task teardown: a purged cookie never fires
    t.purge(5);
    assert!(t.take_expired(Instant::now()).is_empty());
    assert!(t.is_empty());
}

#[test]
fn deadline_table_sweep_dead_drops_gone_cookies() {
    let mut t = DeadlineTable::new();
    t.arm(1, Duration::from_secs(60), DeadlineKind::KaIdle);
    t.arm(2, Duration::from_secs(60), DeadlineKind::H2Read);
    // bulk-removal path (close_idle_connections): keep only cookie 1
    t.sweep_dead(|c| c == 1);
    // past both windows: only the kept cookie expires (cookie 2 was swept)
    assert_eq!(
        t.take_expired(Instant::now() + Duration::from_secs(120)),
        vec![(1, DeadlineKind::KaIdle)]
    );
    assert!(t.is_empty());
}

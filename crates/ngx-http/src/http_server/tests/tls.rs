//! TLS tests: handshake, keepalive, ALPN, SNI selection and large
//! bodies over TLS.
use super::*;
use crate::http_server::tls::parse_client_hello_sni;
use crate::http_server::{HttpServer, ServerHandle};
use std::fs;
use std::io::Read;
use std::net::TcpStream;
use std::path::{Path, PathBuf};

// ---- TLS e2e ----

/// Test certificate verifier: accepts any certificate (for
/// self-signed e2e — the client-side mirror of nginx's
/// ssl_verify_client off semantics).
#[derive(Debug)]
struct AcceptAnyVerifier;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

/// TLS test environment: self-signed certificate (rcgen) +
/// listen ssl server.
fn tls_test_server(name: &str) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let root = test_root(name);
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
            locations: vec![],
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
    spawn_config(config)
}

fn tls_client(addr: SocketAddr) -> (std::net::TcpStream, rustls::ClientConnection) {
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
        .with_no_client_auth();
    let client = rustls::ClientConnection::new(
        Arc::new(cfg),
        rustls::pki_types::ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    (stream, client)
}

/// Full TLS client exchange: drive the handshake → send the
/// request once completed → read the response (status line +
/// headers + CL body; EOF finalize). Per the client-manual
/// pattern: process output must be written back via write_tls
/// (otherwise Finished stalls).
fn tls_exchange(
    stream: &mut TcpStream,
    client: &mut rustls::ClientConnection,
    request: &[u8],
) -> (u16, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut sent_request = false;
    // ClientHello flush (already queued after new — without flushing, a two-way deadlock)
    client.write_tls(&mut *stream).unwrap();
    loop {
        // extract the decrypted plaintext (rustls Reader non-blocking — WouldBlock = none yet)
        let mut r = client.reader();
        match std::io::Read::read_to_end(&mut r, &mut buf) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("tls plaintext: {}", e),
        }
        if !sent_request && !client.is_handshaking() {
            // handshake complete → send the request (before the blocking read — in the
            // second-request scenario, reading first would deadlock both ways)
            let mut w = client.writer();
            std::io::Write::write_all(&mut w, request).unwrap();
            sent_request = true;
            client.write_tls(&mut *stream).unwrap();
            continue;
        }
        if sent_request {
            // integrity decision: header block + CL body
            let complete = buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|hs| {
                    let head = String::from_utf8_lossy(&buf[..hs]).into_owned();
                    let cl: usize = head
                        .lines()
                        .skip(1)
                        .filter_map(|l| l.split_once(':'))
                        .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                        .map(|(_, v)| v.trim().parse().unwrap_or(0))
                        .next()
                        .unwrap_or(0);
                    buf.len() >= hs + 4 + cl
                })
                .unwrap_or(false);
            if complete {
                break;
            }
        }
        let n = stream.read(&mut tmp).unwrap();
        if n == 0 {
            // EOF: wrap-up handling (no close_notify scenario)
            let _ = client.process_new_packets();
            let mut r = client.reader();
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
            break;
        }
        // feed + process interleaved (the rustls backpressure protocol):
        // read_tls consumes at most the deframer's spare capacity per call
        // (the slice reader auto-advances), and process_new_packets pops
        // complete records to free that capacity — feeding a whole chunk
        // without processing hits the deframer limit ("message buffer
        // full"), and ignoring the consumed count silently drops tail
        // bytes and desynchronizes the record stream
        let mut rest: &[u8] = &tmp[..n];
        while !rest.is_empty() {
            if client.read_tls(&mut rest).unwrap() == 0 {
                break;
            }
            client.process_new_packets().unwrap();
            let mut r = client.reader();
            match std::io::Read::read_to_end(&mut r, &mut buf) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("tls plaintext: {}", e),
            }
        }
        // write back the handshake messages produced by process (cf. the wants_write semantics)
        client.write_tls(&mut *stream).unwrap();
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap().to_string();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let hs = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap();
    (status, buf[hs..].to_vec())
}

#[test]
fn tls_get_200() {
    let (jh, handle, addr) = tls_test_server("tls200");
    let (mut stream, mut client) = tls_client(addr);
    let (status, body) = tls_exchange(
        &mut stream,
        &mut client,
        b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(body, b"hello world");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tls200"));
}

#[test]
fn tls_keepalive_two_requests() {
    // two requests on one TLS connection (keep-alive: plaintext pipeline reused after the handshake)
    let (jh, handle, addr) = tls_test_server("tlska");
    let (mut stream, mut client) = tls_client(addr);
    let (status1, body1) = tls_exchange(
        &mut stream,
        &mut client,
        b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(status1, 200);
    assert_eq!(body1, b"hello world");
    // second request: reuses the same TLS connection (tls_exchange idempotent — when the
    // handshake is complete, the first loop iteration sends the request)
    let (status2, body2) = tls_exchange(
        &mut stream,
        &mut client,
        b"GET /index.html HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status2, 200);
    assert_eq!(body2, b"<h1>index</h1>");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlska"));
}

/// TLS graceful close: close_notify sent before connection
/// destruction (mirrors ngx_ssl_shutdown). rustls-side
/// observation: `IoState::peer_has_closed` (the
/// has_received_close_notify sticky flag — the alert may already
/// have been consumed during the exchange, still reachable).
#[test]
fn tls_close_notify() {
    let (jh, handle, addr) = tls_test_server("tlscn");
    let (mut stream, mut client) = tls_client(addr);
    let (status, body) = tls_exchange(
        &mut stream,
        &mut client,
        b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(body, b"hello world");

    // server closes the connection: the close_notify record should arrive before FIN
    let mut tmp = [0u8; 4096];
    let mut closed = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !closed && std::time::Instant::now() < deadline {
        // sticky-state pre-check (an alert may already have been processed during exchange)
        closed = client.process_new_packets().unwrap().peer_has_closed();
        if closed {
            break;
        }
        match stream.read(&mut tmp) {
            Ok(0) => break, // EOF without close_notify
            Ok(n) => {
                client.read_tls(&mut &tmp[..n]).unwrap();
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break, // read timeout
            Err(e) => panic!("tls read: {}", e),
        }
    }
    assert!(closed, "未收到 close_notify");
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlscn"));
}

#[test]
fn tls_alpn_h2_get() {
    // TLS ALPN negotiates h2
    let (jh, handle, addr) = tls_test_server("tlsalpn");
    let url = format!("https://{}/hello.txt", addr);
    let body = curl_h2(&["--insecure", "--http2"], &url);
    assert!(body.contains("hello world"), "TLS h2 响应异常: {:?}", body);
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlsalpn"));
}

/// An http/1.1-only ALPN offer is served over HTTP/1.1 (cf. the
/// nginx ALPN list h2 + http/1.1 — an h2-only list rejected such
/// clients at the handshake).
#[test]
fn tls_alpn_http11_only_get() {
    let (jh, handle, addr) = tls_test_server("tlsalpn11");
    let url = format!("https://{}/hello.txt", addr);
    let body = curl_h2(&["--insecure", "--http1.1"], &url);
    assert!(
        body.contains("hello world"),
        "TLS http/1.1 响应异常: {:?}",
        body
    );
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(std::env::temp_dir().join("ioring-http-test-tlsalpn11"));
}

/// TLS large-response streaming regression: a multi-chunk file
/// body over TLS (h1 chunk loop and h2 frame-batch path) must
/// arrive complete — previously the transfer stalled after the
/// first write cycle, truncating every TLS response larger than
/// a single record batch.
#[test]
fn tls_large_body_h1() {
    let (jh, handle, addr) = tls_test_server("tlsbig1");
    let root = std::env::temp_dir().join("ioring-http-test-tlsbig1");
    let unit = b"anginx-tls-large-body-regression-0123456789";
    let mut body: Vec<u8> = Vec::with_capacity(307200);
    while body.len() < 307200 {
        body.extend_from_slice(unit);
    }
    body.truncate(307200);
    fs::write(root.join("big.bin"), &body).unwrap();
    let (mut stream, mut client) = tls_client(addr);
    let (status, got) = tls_exchange(
        &mut stream,
        &mut client,
        b"GET /big.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(
        got.len(),
        body.len(),
        "TLS h1 大响应被截断: 收到 {} 字节, 期望 {}",
        got.len(),
        body.len()
    );
    assert_eq!(got, body);
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Same large-body regression over TLS + ALPN h2 (the frame-batch
/// write path encrypts the whole frame set in one pass).
#[test]
fn tls_large_body_h2() {
    let (jh, handle, addr) = tls_test_server("tlsbig2");
    let root = std::env::temp_dir().join("ioring-http-test-tlsbig2");
    let unit = b"anginx-tls-large-body-regression-0123456789";
    let mut body: Vec<u8> = Vec::with_capacity(307200);
    while body.len() < 307200 {
        body.extend_from_slice(unit);
    }
    body.truncate(307200);
    fs::write(root.join("big.bin"), &body).unwrap();
    let url = format!("https://{}/big.bin", addr);
    let out = curl_h2(&["--insecure", "--http2"], &url);
    assert_eq!(
        out.len(),
        body.len(),
        "TLS h2 大响应被截断: 收到 {} 字节, 期望 {}",
        out.len(),
        body.len()
    );
    assert_eq!(out.as_bytes(), &body[..]);
    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// SNI multi-certificate selection (mirrors ngx_http_ssl_module's
/// server_name → certificate): exact / leading wildcard /
/// miss-fallback (default_server semantics) — three paths,
/// asserting the peer certificate matches the expected DER.
/// parse_client_hello_sni (minimal ClientHello construction —
/// record + handshake header + fixed-length fields + SNI
/// extension; truncated/non-handshake → None).
#[test]
fn parse_client_hello_sni_unit() {
    // server_name extension data: list(len2 + entry(type1 + len2 + name))
    let mut ext_data = Vec::new();
    let entry: Vec<u8> = {
        let mut e = Vec::new();
        e.push(0u8); // host_name
        e.extend_from_slice(&9u16.to_be_bytes());
        e.extend_from_slice(b"test.host");
        e
    };
    ext_data.extend_from_slice(&(entry.len() as u16).to_be_bytes());
    ext_data.extend_from_slice(&entry);

    let mut ch = Vec::new();
    ch.extend_from_slice(&[3, 3]); // client_version(2) (uint16)
    ch.extend_from_slice(&[0u8; 32]); // random
    ch.push(0); // session_id len
    ch.extend_from_slice(&[0, 2, 0x00, 0x2f]); // cipher_suites(2)
    ch.extend_from_slice(&[1, 0]); // compression
    ch.extend_from_slice(&((ext_data.len() + 4) as u16).to_be_bytes()); // extensions len (incl. type/len headers)
    ch.extend_from_slice(&0u16.to_be_bytes()); // ext type: server_name
    ch.extend_from_slice(&(ext_data.len() as u16).to_be_bytes()); // ext len
    ch.extend_from_slice(&ext_data);

    let hs_len = ch.len();
    let mut buf = Vec::new();
    buf.push(0x16); // TLS record: handshake
    buf.extend_from_slice(&[3, 3]);
    buf.extend_from_slice(&((4 + hs_len) as u16).to_be_bytes()); // record len
    buf.push(1); // handshake type: ClientHello
    buf.extend_from_slice(&[(hs_len >> 16) as u8, (hs_len >> 8) as u8, hs_len as u8]);
    buf.extend_from_slice(&ch);

    assert_eq!(parse_client_hello_sni(&buf).as_deref(), Some("test.host"));
    // truncated (record declared length beyond actual receipt) → None (fragmented ClientHello retry)
    assert_eq!(parse_client_hello_sni(&buf[..buf.len() - 5]), None);
    // non-handshake record → None
    assert_eq!(
        parse_client_hello_sni(&[0x17, 3, 3, 0, 5, 0, 0, 0, 0, 0]),
        None
    );
    // empty buffer → None
    assert_eq!(parse_client_hello_sni(&[]), None);
}

#[test]
fn tls_sni_multi_cert_selection() {
    let cert_a = rcgen::generate_simple_self_signed(vec!["alpha.local".to_string()]).unwrap();
    let cert_w = rcgen::generate_simple_self_signed(vec!["wild.local".to_string()]).unwrap();
    let cert_f = rcgen::generate_simple_self_signed(vec!["fallback.local".to_string()]).unwrap();
    // longest-suffix / trailing-wildcard / regex case certificates (cf. the wc_head/wc_tail chain +
    // regex server_name)
    let cert_ds = rcgen::generate_simple_self_signed(vec!["sub.deep.local".to_string()]).unwrap();
    let cert_d = rcgen::generate_simple_self_signed(vec!["deep.local".to_string()]).unwrap();
    let cert_t = rcgen::generate_simple_self_signed(vec!["tailwild.example".to_string()]).unwrap();
    let cert_r = rcgen::generate_simple_self_signed(vec!["regex.sni".to_string()]).unwrap();
    let root = test_root("sni");
    let write_cert = |name: &str, c: &rcgen::Certificate, kp: &rcgen::KeyPair| {
        let cp = root.join(format!("{}.pem", name));
        let kpath = root.join(format!("{}.key", name));
        fs::write(&cp, c.pem()).unwrap();
        fs::write(&kpath, kp.serialize_pem()).unwrap();
        (cp, kpath)
    };
    let (ca, ka) = write_cert("a", &cert_a.cert, &cert_a.key_pair);
    let (cw, kw) = write_cert("w", &cert_w.cert, &cert_w.key_pair);
    let (cf, kf) = write_cert("f", &cert_f.cert, &cert_f.key_pair);
    let (cds, kds) = write_cert("ds", &cert_ds.cert, &cert_ds.key_pair);
    let (cd, kd) = write_cert("d", &cert_d.cert, &cert_d.key_pair);
    let (ct, kt) = write_cert("t", &cert_t.cert, &cert_t.key_pair);
    let (cr, kr) = write_cert("r", &cert_r.cert, &cert_r.key_pair);
    // shared listener: all vhosts declare the pre-bound address — one
    // listener group (a `:0` declaration per server would split them
    // onto independent listeners)
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.addr;
    let server = |names: Vec<&str>, cert: PathBuf, key: PathBuf| ServerConfig {
        sub_filter: Default::default(),

        if_modified_since: None,
        listen: addr,
        fastcgi: Default::default(),
        server_name: names.into_iter().map(String::from).collect(),
        default_server: false,
        root: root.clone(),
        index: vec!["index.html".into()],
        locations: vec![],
        etag: false,
        autoindex: false,
        error_pages: None,
        client_max_body_size: None,
        gzip: crate::config::GzipOverride::default(),
        proxy_pass: None,
        proxy_timeout: Default::default(),
        ssl: true,
        reuseport: false,
        ssl_certificate: Some(cert),
        ssl_certificate_key: Some(key),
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
        servers: vec![
            server(vec!["alpha.local"], ca, ka),
            server(vec!["*.wild.local"], cw, kw),
            server(vec![], cf, kf), // fallback (default_server semantics)
            server(vec!["*.sub.deep.local"], cds, kds), // longest-suffix winner
            server(vec!["*.deep.local"], cd, kd), // short suffix
            server(vec!["tailwild.*"], ct, kt), // trailing wildcard
            server(vec!["~^regex\\.sni$"], cr, kr), // regex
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

    let check_cert = |sni: &str, expect: &rcgen::Certificate| {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
            .with_no_client_auth();
        let mut client = rustls::ClientConnection::new(
            Arc::new(cfg),
            rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap(),
        )
        .unwrap();
        client.write_tls(&mut stream).unwrap();
        let mut tmp = [0u8; 4096];
        while client.is_handshaking() {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "SNI {} 握手中断", sni);
            client.read_tls(&mut &tmp[..n]).unwrap();
            client.process_new_packets().unwrap();
            client.write_tls(&mut stream).unwrap();
        }
        let peer = client.peer_certificates();
        assert_eq!(
            peer.and_then(|p| p.first()).map(|c| c.as_ref()),
            Some(expect.der().as_ref()),
            "SNI {} 证书不符期望",
            sni
        );
    };

    check_cert("alpha.local", &cert_a.cert); // exact match
    check_cert("x.wild.local", &cert_w.cert); // first-label wildcard
    check_cert("no.match.local", &cert_f.cert); // miss → fallback
    check_cert("localhost", &cert_f.cert); // unregistered name → fallback
                                           // longest suffix wins (cf. the wc_head chain): *.sub.deep.local beats
                                           // *.deep.local
    check_cert("x.sub.deep.local", &cert_ds.cert);
    check_cert("y.deep.local", &cert_d.cert);
    // trailing wildcard prefix.* (cf. wc_tail)
    check_cert("tailwild.example", &cert_t.cert);
    // regex server_name (cf. the ngx_http_core_server_name regex)
    check_cert("regex.sni", &cert_r.cert);

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// SNI server preference (mirrors ngx_http_ssl_servername — the
/// SNI-matched server becomes the connection's default virtual
/// host; an SNI miss falls back to the listener default (the
/// first declared server)).
#[test]
fn tls_sni_server_preference() {
    let cert_a = rcgen::generate_simple_self_signed(vec!["sni-a.local".to_string()]).unwrap();
    let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let root_a = test_root("sni-pref-a");
    let root_b = test_root("sni-pref-b");
    fs::write(root_a.join("marker.txt"), b"A-body").unwrap();
    fs::write(root_b.join("marker.txt"), b"B-body").unwrap();
    let write_cert = |name: &str, c: &rcgen::Certificate, kp: &rcgen::KeyPair| {
        let cp = Path::new("/tmp").join(format!("anginx-snipay-{}.pem", name));
        let kpath = Path::new("/tmp").join(format!("anginx-snipay-{}.key", name));
        fs::write(&cp, c.pem()).unwrap();
        fs::write(&kpath, kp.serialize_pem()).unwrap();
        (cp, kpath)
    };
    let (ca, ka) = write_cert("a", &cert_a.cert, &cert_a.key_pair);
    let (cb, kb) = write_cert("b", &cert_b.cert, &cert_b.key_pair);
    // shared listener: both vhosts declare the pre-bound address — one
    // listener group (a `:0` declaration per server would split them
    // onto independent listeners)
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.addr;
    let server = |names: Vec<&str>, root: PathBuf, cert: PathBuf, key: PathBuf| ServerConfig {
        sub_filter: Default::default(),
        if_modified_since: None,
        listen: addr,
        fastcgi: Default::default(),
        server_name: names.into_iter().map(String::from).collect(),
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
        ssl: true,
        reuseport: false,
        ssl_certificate: Some(cert),
        ssl_certificate_key: Some(key),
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
    // declaration order: B first (no name → listener default) + A second (SNI-hit target)
    let config = Arc::new(HttpConfig {
        sub_filter: Default::default(),
        if_modified_since: Default::default(),
        servers: vec![
            server(vec![], root_b.clone(), cb, kb),
            server(vec!["sni-a.local"], root_a.clone(), ca, ka),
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

    // custom SNI client (cf. tls_client — ServerName parameterized)
    let tls_client_sni = |sni: &str| -> (std::net::TcpStream, rustls::ClientConnection) {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
            .with_no_client_auth();
        let client = rustls::ClientConnection::new(
            Arc::new(cfg),
            rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap(),
        )
        .unwrap();
        (stream, client)
    };

    let req = b"GET /marker.txt HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n";

    // SNI hit → Host-miss requests go to A (SNI server preference)
    let (mut stream, mut client) = tls_client_sni("sni-a.local");
    let (status, body) = tls_exchange(&mut stream, &mut client, req);
    assert_eq!(status, 200);
    assert_eq!(body, b"A-body", "SNI 命中 server 应为默认");

    // SNI miss → listener default (first declaration B)
    let (mut stream, mut client) = tls_client_sni("other.local");
    let (status, body) = tls_exchange(&mut stream, &mut client, req);
    assert_eq!(status, 200);
    assert_eq!(body, b"B-body", "SNI 未命中 → listener 默认");

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(root_a);
    let _ = fs::remove_dir_all(root_b);
    let _ = fs::remove_file("/tmp/anginx-snipay-a.pem");
    let _ = fs::remove_file("/tmp/anginx-snipay-a.key");
    let _ = fs::remove_file("/tmp/anginx-snipay-b.pem");
    let _ = fs::remove_file("/tmp/anginx-snipay-b.key");
}

/// Cross-listener SNI is scoped (cf. ngx_http_ssl_servername searching
/// `hc->addr_conf->virtual_names`): a connection on one TLS listener
/// never selects another listener's server — neither the virtual host
/// nor its certificate (the resolver is per-listener too).
#[test]
fn cross_listener_tls_sni_scoped() {
    let cert_b0 = rcgen::generate_simple_self_signed(vec!["b0.local".to_string()]).unwrap();
    let cert_a1 = rcgen::generate_simple_self_signed(vec!["a1.local".to_string()]).unwrap();
    let root_b0 = test_root("xssl_b0");
    let root_a1 = test_root("xssl_a1");
    fs::write(root_b0.join("marker.txt"), b"B0-body").unwrap();
    fs::write(root_a1.join("marker.txt"), b"A1-body").unwrap();
    let write_cert = |name: &str, c: &rcgen::Certificate, kp: &rcgen::KeyPair| {
        let cp = Path::new("/tmp").join(format!("anginx-xssl-{}.pem", name));
        let kpath = Path::new("/tmp").join(format!("anginx-xssl-{}.key", name));
        fs::write(&cp, c.pem()).unwrap();
        fs::write(&kpath, kp.serialize_pem()).unwrap();
        (cp, kpath)
    };
    let (cb0, kb0) = write_cert("b0", &cert_b0.cert, &cert_b0.key_pair);
    let (ca1, ka1) = write_cert("a1", &cert_a1.cert, &cert_a1.key_pair);
    let server = |names: Vec<&str>, root: PathBuf, cert: PathBuf, key: PathBuf| ServerConfig {
        sub_filter: Default::default(),
        if_modified_since: None,
        listen: "127.0.0.1:0".parse().unwrap(), // intentional: one listener per vhost
        fastcgi: Default::default(),
        server_name: names.into_iter().map(String::from).collect(),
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
        ssl: true,
        reuseport: false,
        ssl_certificate: Some(cert),
        ssl_certificate_key: Some(key),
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
        servers: vec![
            server(vec!["b0.local"], root_b0.clone(), cb0, kb0),
            server(vec!["a1.local"], root_a1.clone(), ca1, ka1),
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
    let mut srv = HttpServer::bind(config).unwrap();
    let addrs = srv.local_addrs();
    assert_eq!(addrs.len(), 2, "两个独立 TLS 监听器");
    let handle = srv.handle();
    let jh = std::thread::spawn(move || {
        srv.run().expect("server run failed");
    });

    // handshake + peer-certificate capture + request exchange
    let probe = |addr: SocketAddr, sni: &str| -> (u16, Vec<u8>, Option<Vec<u8>>) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier))
            .with_no_client_auth();
        let mut client = rustls::ClientConnection::new(
            Arc::new(cfg),
            rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap(),
        )
        .unwrap();
        client.write_tls(&mut stream).unwrap();
        let mut tmp = [0u8; 4096];
        while client.is_handshaking() {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "SNI {} 握手中断", sni);
            client.read_tls(&mut &tmp[..n]).unwrap();
            client.process_new_packets().unwrap();
            client.write_tls(&mut stream).unwrap();
        }
        let cert_der = client
            .peer_certificates()
            .and_then(|p| p.first())
            .map(|c| c.as_ref().to_vec());
        let req = b"GET /marker.txt HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n";
        let (status, body) = tls_exchange(&mut stream, &mut client, req);
        (status, body, cert_der)
    };

    // same listener: SNI hit serves its own vhost + certificate
    let (status, body, cert) = probe(addrs[0], "b0.local");
    assert_eq!(status, 200);
    assert_eq!(body, b"B0-body", "同监听器 SNI 命中");
    assert_eq!(
        cert.as_deref(),
        Some(cert_b0.cert.der().as_ref()),
        "同监听器证书"
    );

    // cross-listener: SNI names listener 1's server — must not hijack
    // the virtual host nor leak its certificate
    let (status, body, cert) = probe(addrs[0], "a1.local");
    assert_eq!(status, 200);
    assert_eq!(
        body, b"B0-body",
        "跨监听器 SNI 不应劫持 server（应回落本监听器默认）"
    );
    assert_eq!(
        cert.as_deref(),
        Some(cert_b0.cert.der().as_ref()),
        "跨监听器 SNI 不应泄漏他监听器证书"
    );

    // positive control on listener 1
    let (status, body, cert) = probe(addrs[1], "a1.local");
    assert_eq!(status, 200);
    assert_eq!(body, b"A1-body");
    assert_eq!(
        cert.as_deref(),
        Some(cert_a1.cert.der().as_ref()),
        "监听器 1 证书"
    );

    handle.stop();
    jh.join().unwrap();
    let _ = fs::remove_dir_all(&root_b0);
    let _ = fs::remove_dir_all(&root_a1);
    let _ = fs::remove_file("/tmp/anginx-xssl-b0.pem");
    let _ = fs::remove_file("/tmp/anginx-xssl-b0.key");
    let _ = fs::remove_file("/tmp/anginx-xssl-a1.pem");
    let _ = fs::remove_file("/tmp/anginx-xssl-a1.key");
}

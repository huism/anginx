//! TLS server sessions, SNI resolution and material loading
//! (cf. ngx_http_ssl_module.c — the listen-socket-level ssl flag
//! and the certificate-chain handling).
use super::*;
use crate::config;
use crate::config::ServerConfig;
use crate::h2::{H2Conn, PREFACE};
use io_uring::opcode;
use io_uring::types::Fd;
use ngx_core::slab::Cookie;
#[cfg(target_os = "linux")]
use rustls::ServerConnection;
use std::io;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

/// TLS session (subset of ngx_http_ssl_module's ssl connection).
///
/// Model: rustls synchronous in-memory state machine driven by
/// io_uring non-blocking fds.
/// - `in_buf`: unconsumed kernel → rustls bytes (CQE data appended;
///   consumed by read_tls)
/// - `out_buf`/`write_off`: pending rustls → kernel bytes (dedicated
///   write SQE during the handshake; after establishment, response
///   ciphertext is sent via the conn.write_buf mechanism)
pub(super) struct TlsSession {
    /// rustls connection (**shared via Arc<Mutex>** — h2 proxy stream
    /// tasks access the same ServerConnection concurrently with the
    /// conn read path when writing response frames on its behalf;
    /// mutex contention is minimal under the busy single-writer
    /// discipline)
    pub(super) inner: Arc<Mutex<ServerConnection>>,
    pub(super) in_buf: Vec<u8>,
    pub(super) out_buf: Vec<u8>,
    pub(super) write_off: usize,
    /// Handshake-phase direction (read/write SQEs share user_data —
    /// disambiguated by direction)
    pub(super) expecting_write: bool,
    /// ClientHello SNI (input to cf. ngx_ssl_get_server_name — parsed
    /// once during the first read; drives SNI server preference after
    /// the handshake completes)
    pub(super) sni: Option<String>,
}

impl TlsSession {
    /// Advance rustls: consume in_buf (read_tls) → process_new_packets
    /// → produce out_buf when wants_write. Returns whether the
    /// handshake has completed.
    pub(super) fn pump(&mut self) -> io::Result<bool> {
        let mut rs = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // exit when there is no data to feed (wait for the next network CQE; when wants_read is true
            // idling would cause an infinite loop — cf. read_tls advancing only when data exists)
            if self.in_buf.is_empty() {
                break;
            }
            let mut cursor = std::io::Cursor::new(std::mem::take(&mut self.in_buf));
            let r = rs.read_tls(&mut cursor);
            match r {
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    self.in_buf = cursor.into_inner();
                    if self.in_buf.is_empty() {
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    self.in_buf = cursor.into_inner();
                    return Err(e);
                }
            }
            let pos = cursor.position() as usize;
            self.in_buf = cursor.into_inner();
            self.in_buf.drain(..pos);
            rs.process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if !rs.wants_read() {
                break;
            }
        }
        if rs.wants_write() {
            rs.write_tls(&mut self.out_buf)
                .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))?;
        }
        Ok(!rs.is_handshaking())
    }

    /// Extract decrypted application data (after the handshake
    /// completes; the rustls Reader is non-blocking — WouldBlock = no
    /// plaintext yet, treated as empty).
    pub(super) fn read_plain(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        let mut rs = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut reader = rs.reader();
        match std::io::Read::read_to_end(&mut reader, out) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

// ---- helpers ----

/// TLS certificate/key material loading (mirrors ngx_http_ssl_module's
/// certificate/key handling; PEM).
pub(super) fn load_tls_material(
    cert_path: &Path,
    key_path: &Path,
) -> io::Result<(
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
)> {
    let cert_pem = std::fs::read(cert_path)?;
    let key_pem = std::fs::read(key_path)?;
    let mut cert_input = cert_pem.as_slice();
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_input)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no certificates in PEM",
        ));
    }
    let mut key_input = key_pem.as_slice();
    let key = rustls_pemfile::private_key(&mut key_input)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no private key in PEM"))?;
    Ok((certs, key))
}

/// SNI multi-certificate resolver (mirrors ngx_http_ssl_module's
/// server_name → certificate selection + default fallback).
/// Matching rules (deviation note: nginx also has regex server_name
/// and longest-suffix preference — this project supports exact
/// matches and leading wildcards `*.name`):
/// 1. exact match (case-insensitive) first
/// 2. wildcard `*.suffix` next
/// 3. no SNI / no hit → fallback (the first ssl server without
///    server_name, otherwise the first entry — mirrors the
///    default_server semantics)
#[derive(Debug)]
pub(super) struct SniEntry {
    /// Non-regex name list (exact/wildcard matching —
    /// match_wildcard_names)
    pub(super) plain: Vec<String>,
    /// Regex server_names (`~pat`; scanned in declaration order —
    /// mirrors ngx_http_core_server_name's regex semantics)
    pub(super) regexes: Vec<config::CompiledRegex>,
    pub(super) ck: Arc<rustls::sign::CertifiedKey>,
}

#[derive(Debug)]
pub(super) struct SniResolver {
    pub(super) entries: Vec<SniEntry>,
    pub(super) fallback: Arc<rustls::sign::CertifiedKey>,
}

impl rustls::server::ResolvesServerCert for SniResolver {
    fn resolve(
        &self,
        client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        // ClientHello::server_name already normalized to the DNS lowercase name (IP form → None)
        let sni: Option<String> = client_hello.server_name().map(|n| n.to_lowercase());
        if let Some(name) = sni.as_deref().filter(|n| !n.is_empty()) {
            // exact/wildcard (longest suffix/prefix first — cf. the wc_head/wc_tail chain)
            if let Some(i) =
                config::match_wildcard_names(self.entries.iter().map(|e| e.plain.as_slice()), name)
            {
                return Some(self.entries[i].ck.clone());
            }
            // regex server_name (declaration order)
            for e in &self.entries {
                if e.regexes.iter().any(|re| re.is_match(name)) {
                    return Some(e.ck.clone());
                }
            }
        }
        Some(self.fallback.clone())
    }
}

/// SNI multi-certificate TLS config assembly (mirrors
/// ngx_http_ssl_module: iterate the ssl servers' certificate/key +
/// server_name lists). Called per listener with that listener's server
/// group (cf. ngx_http_ssl_servername's per-addr_conf certificate
/// lookup — the resolver knows only its own group's names). Failure
/// (file read / key mismatch) → Err (the caller degrades to plaintext
/// leniently — deviation kept).
pub(super) fn build_sni_tls_config<'a>(
    servers: impl IntoIterator<Item = &'a ServerConfig>,
) -> io::Result<Arc<rustls::ServerConfig>> {
    let mut entries: Vec<SniEntry> = Vec::new();
    for s in servers {
        if !s.ssl {
            continue;
        }
        let (cert, key) = match (&s.ssl_certificate, &s.ssl_certificate_key) {
            (Some(c), Some(k)) => load_tls_material(c, k)?,
            _ => continue,
        };
        let signing = rustls::crypto::ring::sign::any_supported_type(&key)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // name-list split: non-regex (exact/wildcard) and regex (`~pat` compiled —
        // casing rules cf. server_name_regex)
        let mut plain = Vec::new();
        let mut regexes = Vec::new();
        for n in &s.server_name {
            if let Some(pat) = n.strip_prefix('~') {
                if let Some(re) = config::server_name_regex(pat) {
                    regexes.push(re);
                }
            } else {
                plain.push(n.clone());
            }
        }
        entries.push(SniEntry {
            plain,
            regexes,
            ck: Arc::new(rustls::sign::CertifiedKey::new(cert, signing)),
        });
    }
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no ssl certificate available",
        ));
    }
    // fallback: no-server_name entries preferred (cf. default_server), otherwise the first entry
    let fallback = entries
        .iter()
        .find(|e| e.plain.is_empty())
        .or(entries.first())
        .expect("非空")
        .ck
        .clone();
    #[allow(deprecated)]
    let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(SniResolver { entries, fallback }));
    // ALPN list (cf. the ngx_http_v2_module http2 directive: nginx serves
    // h2 + http/1.1 over TLS — an h2-only list rejects http/1.1-only
    // clients at the handshake ("peer doesn't support any known protocol"))
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Extract server_name from a ClientHello (SNI extension type 0 —
/// mirrors ngx_ssl_get_server_name's input source; minimal parser:
/// TLS record + handshake header + fixed-length field skipping +
/// extension scan. Truncated/malformed → None (SNI preference
/// absent — fall back to the listener default, mirroring the no-SNI
/// path).
pub(super) fn parse_client_hello_sni(buf: &[u8]) -> Option<String> {
    // TLS record: ContentType(1)=0x16 handshake + version(2) + length(2)
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if buf.len() < 5 + rec_len {
        return None; // first read incomplete (ClientHello fragmented) → retry next time
    }
    // Handshake header: type(1)=1 ClientHello + length(3)
    if buf[5] != 1 {
        return None;
    }
    let hs_len = ((buf[6] as usize) << 16) | ((buf[7] as usize) << 8) | buf[8] as usize;
    if buf.len() < 9 + hs_len {
        return None;
    }
    let mut p = 9;
    // client_version(2) + random(32) (cf. the ClientHello structure —
    // ProtocolVersion is uint16)
    p += 2 + 32;
    // session_id (variable length)
    let sid_len = *buf.get(p)? as usize;
    p += 1 + sid_len;
    // cipher_suites (variable length)
    if p + 2 > buf.len() {
        return None;
    }
    let cs_len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2 + cs_len;
    // compression (variable length)
    let comp_len = *buf.get(p)? as usize;
    p += 1 + comp_len;
    // extensions
    if p + 2 > buf.len() {
        return None;
    }
    let ext_len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2;
    let ext_end = (p + ext_len).min(buf.len());
    while p + 4 <= ext_end {
        let etype = u16::from_be_bytes([buf[p], buf[p + 1]]);
        let elen = u16::from_be_bytes([buf[p + 2], buf[p + 3]]) as usize;
        p += 4;
        if p + elen > ext_end {
            return None;
        }
        if etype == 0 {
            // server_name list: len(2) + entries (type 0 host_name,
            // len 2, name) — q skips the list-length field
            let mut q = p + 2;
            let list_end = p + elen;
            while q + 3 <= list_end {
                let ntype = buf[q];
                let nlen = u16::from_be_bytes([buf[q + 1], buf[q + 2]]) as usize;
                q += 3;
                if q + nlen > list_end {
                    return None;
                }
                if ntype == 0 {
                    return String::from_utf8(buf[q..q + nlen].to_vec()).ok();
                }
                q += nlen;
            }
            return None;
        }
        p += elen;
    }
    None
}

impl HttpServer {
    /// TLS handshake CQE (mirrors the ngx_ssl_handshake state
    /// machine; read/write SQEs share user_data — disambiguated by
    /// expecting_write).
    pub(super) fn on_tls_handshake(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        // a real CQE means the kernel finished writing the armed read
        // buffer — release the retention entry (a handshake write CQE
        // finds no entry; the removal is a no-op there)
        self.armed_reads.remove(&cookie);
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.tls.take().expect("tls 会话");
        if res < 0 {
            ngx_core::ngx_warn!("tls handshake io error: {}", res);
            return; // sess/conn drop → close fd
        }
        if res == 0 {
            // peer close (during handshake): cf. ngx_closed_connection
            return;
        }
        if sess.expecting_write {
            // write CQE: consume the sent portion
            sess.write_off += res as usize;
            if sess.write_off >= sess.out_buf.len() {
                sess.out_buf.clear();
                sess.write_off = 0;
            }
        } else {
            // read CQE: client ciphertext into rustls
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes read_buf
            let data: &[u8] = unsafe { std::slice::from_raw_parts(conn.read_buf.as_ptr(), n) };
            sess.in_buf.extend_from_slice(data);
            // SNI parsing (cf. the ngx_ssl_get_server_name input source — first-read
            // attempt; ClientHello fragmented and incomplete → retry on the next read)
            if sess.sni.is_none() {
                sess.sni = parse_client_hello_sni(&sess.in_buf);
            }
        }
        let done = match sess.pump() {
            Ok(d) => d,
            Err(e) => {
                ngx_core::ngx_warn!("tls handshake error: {}", e);
                return; // drop → close fd
            }
        };
        if !sess.out_buf.is_empty() {
            // handshake output not fully sent (ServerHello/Cert/Finished/ticket)
            sess.expecting_write = true;
            conn.tls = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_tls_write(nc);
            return;
        }
        sess.expecting_write = false;
        // SNI server preference (cf. ngx_http_ssl_servername — the SNI-hit
        // server becomes the connection's default virtual host (Host-miss requests
        // fall back to it); matching order same as server_name routing: exact >
        // wildcard (longest suffix/prefix first) > regex; scoped to the
        // accepting listener's server group (cf. the addr_conf virtual_names
        // search). Read before sess moves in)
        if done {
            if let Some(name) = sess.sni.as_deref().filter(|n| !n.is_empty()) {
                let ln = name.to_lowercase();
                let group = self.listener_group(conn.listener_idx);
                let mut idx = config::match_wildcard_names(
                    group
                        .iter()
                        .map(|&i| &self.config.servers[i].server_name[..]),
                    &ln,
                )
                .map(|rel| group[rel]);
                if idx.is_none() {
                    // regex server_name (declaration order — cf. the flattening approximation)
                    for &i in group {
                        let hit = self.config.servers[i].server_name.iter().any(|n| {
                            n.strip_prefix('~')
                                .and_then(crate::config::server_name_regex)
                                .map(|re| re.is_match(&ln))
                                .unwrap_or(false)
                        });
                        if hit {
                            idx = Some(i);
                            break;
                        }
                    }
                }
                conn.sni_server = idx;
            }
        }
        conn.tls = Some(sess);
        if done {
            // handshake complete → plaintext pipeline (Reading state with tls: read decrypts/write encrypts).
            // cf. the client Finished arriving in the same packet as the first request: rustls has
            // decrypted and cached the plaintext — drain it into the pipeline immediately (otherwise the
            // request stalls until the next read; the client idles into deadlock)
            conn.state = ConnState::Reading;
            // the client_header window restarts for the post-handshake
            // request wait (cf. ngx_http_wait_request_handler's
            // ngx_add_timer after the handshake completes — the
            // handshake stall itself was covered by the accept-time
            // window)
            conn.ch_deadline = Some(Instant::now() + conn.ch_timeout);
            // ALPN h2 → h2 mode (cf. the ngx_http_v2 post-handshake initialization)
            let alpn_h2 = conn
                .tls
                .as_ref()
                .and_then(|t| {
                    let rs = t.inner.lock().unwrap_or_else(|e| e.into_inner());
                    rs.alpn_protocol().map(|a| a == b"h2")
                })
                .unwrap_or(false);
            if alpn_h2 {
                conn.h2 = Some(H2Conn::new());
                conn.h2_checked = true;
            }
            let mut plain = Vec::new();
            if let Some(tls) = conn.tls.as_mut() {
                let _ = tls.read_plain(&mut plain);
            }
            if !plain.is_empty() {
                if conn.h2.is_some() {
                    self.feed_h2_tls(conn, &plain);
                } else {
                    self.feed_read_data(conn, &plain);
                }
                return;
            }
        }
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_read(nc);
    }

    // ---- HTTP/2 (cf. a subset of src/http/v2/ngx_http_v2.c) ----

    /// h2 frame data dispatch: feed → event handling → response
    /// frame construction → write-out.
    ///
    /// TLS h2 read dispatch: after ALPN negotiates h2 the preface
    /// must still be validated — and it may span TLS records;
    /// accumulate to 24 bytes, compare, strip, then feed (mirrors
    /// the plaintext h2c detection path; once preface_seen is set,
    /// subsequent reads go straight into feed_h2). Mismatch → close
    /// the connection.
    pub(super) fn feed_h2_tls(&mut self, mut conn: HttpConn, data: &[u8]) {
        let preface_done = conn.h2.as_ref().map(|h| h.preface_seen()).unwrap_or(false);
        if preface_done {
            self.feed_h2(conn, data);
            return;
        }
        let mut buf = mem::take(&mut conn.h2_pre);
        buf.extend_from_slice(data);
        match conn.h2.as_mut().expect("h2 状态机").consume_preface(&buf) {
            Ok(true) => {
                let rest = buf[PREFACE.len()..].to_vec();
                self.feed_h2(conn, &rest);
            }
            Ok(false) => {
                if PREFACE.starts_with(&buf) {
                    // fewer than 24 bytes and still a prefix: wait for more bytes
                    conn.h2_pre = buf;
                    let nc = self.slab.insert(Task::Conn(conn));
                    self.register_read(nc);
                } else {
                    ngx_core::ngx_warn!("tls h2: invalid preface");
                    // drop conn → close fd
                }
            }
            Err(_) => {
                ngx_core::ngx_warn!("tls h2: invalid preface");
                // drop conn → close fd
            }
        }
    }

    /// TLS handshake-phase output send SQE (out_buf[write_off..];
    /// mirrors the handshake write layer).
    pub(super) fn register_tls_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => match c.tls.as_ref() {
                Some(t) => {
                    let buf = &t.out_buf[t.write_off..];
                    (c.fd, buf.as_ptr(), buf.len())
                }
                None => return,
            },
            _ => return,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the out_buf heap address is stable; no modification while TlsHandshake is in flight
        // (state-machine guarantee).
        unsafe {
            self.ring.push(sqe);
        };
    }

    /// Feed plaintext into the rustls send queue and drain the produced
    /// TLS records into `out_buf` (cf. the ngx_ssl_write encryption
    /// segment). rustls buffers plaintext with a per-connection limit
    /// (default 64 KiB) and truncates silently beyond it — `Writer::write`
    /// reports a short count, then `Ok(0)` once the buffer is full — so
    /// the feed loops: write → buffer full → `write_tls` drains the
    /// buffer → retry. A single bulk `write_all` would drop everything
    /// past the limit (the response would truncate mid-body). Returns
    /// false on a TLS error (the caller closes the response).
    pub(super) fn tls_feed_and_drain(
        rs: &mut ServerConnection,
        plain: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> bool {
        let mut off = 0usize;
        while off < plain.len() {
            let mut w = rs.writer();
            match std::io::Write::write(&mut w, &plain[off..]) {
                Ok(0) => {
                    // send buffer full → drain the queued records, freeing space
                    if rs.write_tls(out_buf).is_err() {
                        return false;
                    }
                }
                Ok(n) => off += n,
                Err(_) => return false,
            }
        }
        // final drain: remaining queued plaintext → records
        rs.write_tls(out_buf).is_ok()
    }

    /// write_buf plaintext → TLS encryption (mirrors ngx_ssl_write;
    /// passthrough without TLS).
    pub(super) fn encrypt_write_buf(&mut self, conn: &mut HttpConn) {
        if let Some(tls) = conn.tls.as_mut() {
            tls.out_buf.clear();
            tls.write_off = 0;
            {
                let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                let ok = Self::tls_feed_and_drain(&mut rs, &conn.write_buf, &mut tls.out_buf);
                if !ok {
                    ngx_core::ngx_warn!("tls write error");
                    conn.write_buf.clear();
                } else {
                    conn.write_buf = std::mem::take(&mut tls.out_buf);
                }
            }
        }
    }
}

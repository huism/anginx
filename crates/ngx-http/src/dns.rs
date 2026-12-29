//! Minimal DNS client over UDP (cf. a subset of nginx
//! src/core/ngx_resolver.c — A/AAAA queries, response parsing
//! (incl. NAME compression-pointer skipping), multi-nameserver
//! failover).
//!
//! Covers the core semantic subset of the nginx resolver:
//! → query message encoding (header + QNAME label encoding + QTYPE/QCLASS)
//! → response validation (QR/id/rcode) and ANSWER-section A/AAAA extraction
//! → record TTL extraction (cf. the ngx_resolver node expired
//!   computation — the response TTL is used when `valid=` is unset)
//! → nameserver-by-nameserver failover (a synchronous subset of
//!   ngx_resolver's resend/backup semantics)
//!
//! Deviations (docs/modules.md): no TCP fallback (truncation at
//! 512+ bytes), no resend queue, no event-driven notification and
//! no negative caching — compensated by the upper-layer DnsCache
//! (TTL + polling) and heartbeat polling collection.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

use crate::config::ResolverServer;

/// QTYPE A (cf. ngx_resolver.c query-type constants)
const QTYPE_A: u16 = 1;
/// QTYPE AAAA
const QTYPE_AAAA: u16 = 28;
/// Response buffer cap (UDP datagram; deviation: no TCP fallback)
const RESP_CAP: usize = 2048;

/// Encodes a DNS query message (a subset of the header/QNAME
/// encoding of ngx_resolver_create_name_query).
///
/// ```
/// use ngx_http::dns::encode_query;
///
/// let q = encode_query(0xABCD, "example.com", 1);
/// assert_eq!(&q[0..2], &[0xAB, 0xCD]); // id
/// assert_eq!(q[12], 7); // QNAME first-label length "example"
/// assert_eq!(&q[13..20], b"example");
/// ```
pub fn encode_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64);
    // header: id, flags(RD=1 recursion expected), qdcount=1, ancount=0,
    // nscount=0, arcount=0
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf.extend_from_slice(&[0u8; 6]); // ancount/nscount/arcount = 0
                                      // QNAME: label encoding (cf. the ngx_resolver name serialization); terminated
                                      // by the root label 0
    for label in name.split('.') {
        if label.is_empty() {
            continue; // tolerate a trailing dot (FQDN form) and empty labels
        }
        let label = label.as_bytes();
        let len = label.len().min(63); // protocol limit (defense against over-long input)
        buf.push(len as u8);
        buf.extend_from_slice(&label[..len]);
    }
    buf.push(0);
    // QTYPE + QCLASS(IN)
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf
}

/// Parses a DNS response (a subset of ngx_resolver_process_response:
/// header validation + QUESTION skipping + ANSWER-section extraction
/// by qtype + minimum TTL).
///
/// Returns (address list, minimum record TTL in seconds). Validation
/// failure → io::Error.
///
/// ```
/// use std::net::IpAddr;
/// use ngx_http::dns::{encode_query, parse_response};
///
/// // Build a minimal response: echo the query id, ANCOUNT=1 (the
/// // question section is already fully encoded by encode_query —
/// // rewrite the header fields directly)
/// let mut resp = encode_query(0x1234, "a.b", 1);
/// resp[2] = 0x81; // QR=1, rcode=0
/// resp[3] = 0x00;
/// resp[6] = 0x00;
/// resp[7] = 0x01; // ancount = 1
/// // answer: compression pointer (→ QNAME at offset 12) + TYPE A
/// // + CLASS IN + TTL 60 + A record
/// resp.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01]);
/// resp.extend_from_slice(&60u32.to_be_bytes());
/// resp.extend_from_slice(&[0, 4]); // rdlength = 4 (A record)
/// resp.extend_from_slice(&[93, 184, 216, 34]); // 93.184.216.34
/// let (addrs, ttl) = parse_response(&resp, 0x1234, 1).unwrap();
/// assert_eq!(addrs, vec![IpAddr::from([93, 184, 216, 34])]);
/// assert_eq!(ttl, Some(60));
/// ```
pub fn parse_response(buf: &[u8], id: u16, qtype: u16) -> io::Result<(Vec<IpAddr>, Option<u32>)> {
    if buf.len() < 12 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dns response too short",
        ));
    }
    let rid = u16::from_be_bytes([buf[0], buf[1]]);
    if rid != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dns id mismatch",
        ));
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    if flags & 0x8000 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dns response not QR",
        ));
    }
    if flags & 0x0F != 0 {
        // rcode != 0 (NXDOMAIN/SERVFAIL etc. — cf. the ngx_resolver
        // failure path: the caller treats it as a resolution failure)
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("dns rcode {}", flags & 0x0F),
        ));
    }
    let qd = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let an = u16::from_be_bytes([buf[6], buf[7]]) as usize;

    // QUESTION section skip (a QNAME compression pointer cannot appear in the question —
    // but generic skip handling is harmless)
    let mut pos = 12;
    for _ in 0..qd {
        pos = skip_name(buf, pos)?;
        pos += 4; // QTYPE + QCLASS
    }

    // ANSWER section extraction
    let mut addrs = Vec::new();
    let mut min_ttl: Option<u32> = None;
    for _ in 0..an {
        pos = skip_name(buf, pos)?;
        if pos + 10 > buf.len() {
            break; // truncation defense (cf. the ngx_resolver bad-len path)
        }
        let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        // class(2) skip; ttl(4); rdlength(2)
        let ttl = u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]);
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > buf.len() {
            break;
        }
        if rtype == qtype {
            let ip = match (rtype, rdlen) {
                (QTYPE_A, 4) => {
                    let mut o = [0u8; 4];
                    o.copy_from_slice(&buf[pos..pos + 4]);
                    Some(IpAddr::V4(o.into()))
                }
                (QTYPE_AAAA, 16) => {
                    let mut o = [0u8; 16];
                    o.copy_from_slice(&buf[pos..pos + 16]);
                    Some(IpAddr::V6(o.into()))
                }
                _ => None, // other types (CNAME etc.) skipped
            };
            if let Some(ip) = ip {
                addrs.push(ip);
                min_ttl = Some(match min_ttl {
                    Some(m) => m.min(ttl),
                    None => ttl,
                });
            }
        }
        pos += rdlen;
    }
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dns response has no matching answer",
        ));
    }
    Ok((addrs, min_ttl))
}

/// NAME skipping (cf. ngx_resolver's name deserialization — supports
/// compression pointers 0xC0xx; returns the offset past the pointer
/// target — a compression skip terminates the scan).
fn skip_name(buf: &[u8], mut pos: usize) -> io::Result<usize> {
    // defensive bound: termination is guaranteed within the message length (pointer skip returns +2 directly)
    for _ in 0..buf.len() {
        if pos >= buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dns name truncated",
            ));
        }
        let len = buf[pos] as usize;
        if len & 0xC0 == 0xC0 {
            return Ok(pos + 2); // compression pointer: skipping two bytes ends it
        }
        if len == 0 {
            return Ok(pos + 1); // root label
        }
        pos += 1 + len;
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "dns name loop"))
}

/// Queries the configured nameserver list for a hostname (a
/// synchronous-resolution subset of ngx_resolver: per-server
/// failover, A/AAAA selected by the ipv4/ipv6 switches; blocking
/// call — hosted by the upper-layer DNS background thread).
///
/// Returns (SocketAddr list, TTL): TTL = the `valid` override if
/// set, otherwise the minimum TTL among the response records
/// (None → the upper layer falls back to the 30s default). If all
/// servers fail → the last io::Error.
pub fn resolve(
    servers: &[ResolverServer],
    host: &str,
    port: u16,
    ipv4: bool,
    ipv6: bool,
    timeout: Duration,
    valid: Option<Duration>,
) -> io::Result<(Vec<SocketAddr>, Option<Duration>)> {
    if servers.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no resolver configured",
        ));
    }
    let mut last_err = io::Error::other("no resolver queried");
    let mut got: Vec<SocketAddr> = Vec::new();
    let mut resp_ttl: Option<u32> = None;
    for srv in servers {
        let mut ok_any = false;
        for (enabled, qtype) in [(ipv4, QTYPE_A), (ipv6, QTYPE_AAAA)] {
            if !enabled {
                continue;
            }
            match query_one(srv, host, qtype, timeout) {
                Ok((addrs, ttl)) => {
                    ok_any = true;
                    for a in addrs {
                        got.push(SocketAddr::new(a, port));
                    }
                    if let Some(t) = ttl {
                        // multiple records/queries take the minimum TTL (cf. the conservative
                        // semantics of the ngx_resolver node expired)
                        resp_ttl = Some(resp_ttl.map(|m: u32| m.min(t)).unwrap_or(t));
                    }
                }
                Err(e) => last_err = e, // family-level failure continues to the next server
            }
        }
        if ok_any && !got.is_empty() {
            // cf. ngx_resolver: the first successful server stops the loop (simplification of
            // backup semantics — no full concurrent querying)
            let ttl = valid.or_else(|| resp_ttl.map(|t| Duration::from_secs(t as u64)));
            return Ok((got, ttl));
        }
    }
    Err(last_err)
}

/// A single query to one server (UDP: bind an ephemeral port →
/// set_read_timeout → send/recv → parse).
fn query_one(
    srv: &ResolverServer,
    host: &str,
    qtype: u16,
    timeout: Duration,
) -> io::Result<(Vec<IpAddr>, Option<u32>)> {
    // query id: nanosecond noise truncated to 16 bits (cf. the ngx_resolver random id —
    // a subset without RNG dependency)
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u16)
        .unwrap_or(0x1234);
    let qbuf = encode_query(nanos, host, qtype);
    // bind picks the v4/v6 local address per query family (AAAA needs a v6 socket)
    let sock = if qtype == QTYPE_AAAA {
        UdpSocket::bind("[::]:0")?
    } else {
        UdpSocket::bind("0.0.0.0:0")?
    };
    sock.set_read_timeout(Some(timeout))?;
    let target = SocketAddr::new(srv.addr, srv.port);
    sock.send_to(&qbuf, target)?;
    let mut buf = [0u8; RESP_CAP];
    let (n, _from) = sock.recv_from(&mut buf)?;
    parse_response(&buf[..n], nanos, qtype)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encoding: label structure + trailing root + QTYPE/QCLASS
    #[test]
    fn query_encoding() {
        let q = encode_query(0x42, "ngx.test.", 28);
        assert_eq!(u16::from_be_bytes([q[0], q[1]]), 0x42);
        assert_eq!(u16::from_be_bytes([q[4], q[5]]), 1); // qdcount
        assert_eq!(q[12], 3);
        assert_eq!(&q[13..16], b"ngx");
        assert_eq!(q[16], 4);
        assert_eq!(&q[17..21], b"test");
        assert_eq!(q[21], 0); // root label
        assert_eq!(u16::from_be_bytes([q[22], q[23]]), QTYPE_AAAA);
        assert_eq!(u16::from_be_bytes([q[24], q[25]]), 1); // QCLASS IN
    }

    /// Builds a full response (question + compression-pointer answer) helper
    fn build_response(id: u16, flags: u16, ancount: u16, answers: &[&[u8]]) -> Vec<u8> {
        let mut q = encode_query(id, "a.b", QTYPE_A);
        q[2] = (flags >> 8) as u8;
        q[3] = (flags & 0xFF) as u8;
        q[4] = 0;
        q[5] = 1; // qdcount = 1
        q[6] = (ancount >> 8) as u8;
        q[7] = (ancount & 0xFF) as u8;
        // the question section (QNAME + QTYPE/QCLASS) is fully encoded by
        // encode_query — append the answer record directly
        for a in answers {
            q.extend_from_slice(a);
        }
        q
    }

    /// Parsing: A record + TTL; compression-pointer skipping
    #[test]
    fn response_parsing_a() {
        // compression pointer targets offset 12 (the question QNAME start)
        let ans: &[u8] = &[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0, 0, 0, 60, 0, 4, 10, 0, 0, 1,
        ];
        let resp = build_response(7, 0x8180, 1, &[ans]);
        let (addrs, ttl) = parse_response(&resp, 7, QTYPE_A).unwrap();
        assert_eq!(addrs, vec![IpAddr::from([10, 0, 0, 1])]);
        assert_eq!(ttl, Some(60));
    }

    /// Parsing: AAAA record, 16 bytes
    #[test]
    fn response_parsing_aaaa() {
        let mut ans = vec![0xC0, 0x0C, 0x00, 0x1C, 0x00, 0x01];
        ans.extend_from_slice(&300u32.to_be_bytes());
        ans.extend_from_slice(&16u16.to_be_bytes());
        let mut v6 = [0u8; 16];
        v6[..4].copy_from_slice(&[0x20, 0x01, 0x0D, 0xB8]);
        v6[15] = 1;
        ans.extend_from_slice(&v6);
        let resp = build_response(9, 0x8180, 1, &[&ans]);
        let (addrs, ttl) = parse_response(&resp, 9, QTYPE_AAAA).unwrap();
        assert_eq!(addrs.len(), 1);
        assert_eq!(ttl, Some(300));
        match addrs[0] {
            IpAddr::V6(v6) => assert_eq!(v6.octets()[15], 1),
            _ => panic!("expected v6"),
        }
    }

    /// Validation failure paths: id mismatch / not QR / rcode != 0 / no matching answer
    #[test]
    fn response_validation_failures() {
        let ans: &[u8] = &[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0, 0, 0, 60, 0, 4, 10, 0, 0, 1,
        ];
        let resp = build_response(7, 0x8180, 1, &[ans]);
        // id mismatch
        assert!(parse_response(&resp, 8, QTYPE_A).is_err());
        // not QR (query-message shape)
        let q = encode_query(7, "a.b", QTYPE_A);
        assert!(parse_response(&q, 7, QTYPE_A).is_err());
        // rcode=3 NXDOMAIN
        let nx = build_response(7, 0x8183, 0, &[]);
        assert!(parse_response(&nx, 7, QTYPE_A).is_err());
        // type mismatch (asked A, answered AAAA) → no matching answer
        let resp6 = build_response(7, 0x8180, 1, &[ans]);
        assert!(parse_response(&resp6, 7, QTYPE_AAAA).is_err());
    }

    /// Truncation defense: out-of-bounds rdlength does not panic
    #[test]
    fn response_truncated_defensive() {
        let resp = build_response(
            7,
            0x8180,
            1,
            &[&[0xC0, 0x0C, 0x00, 0x01, 0, 0, 0, 60, 0, 99]],
        );
        // rdlength 99 out of bounds → defensive break → no-matching-answer error
        assert!(parse_response(&resp, 7, QTYPE_A).is_err());
    }

    /// resolve: empty server list errors; unreachable servers all fail → Err
    #[test]
    fn resolve_failure_paths() {
        let err = resolve(
            &[],
            "x.test",
            80,
            true,
            true,
            Duration::from_millis(50),
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // 127.0.0.1:1 has no service → UDP send succeeds but recv times out/refuses
        let servers = [ResolverServer {
            addr: "127.0.0.1".parse().unwrap(),
            port: 1,
        }];
        let t0 = std::time::Instant::now();
        let r = resolve(
            &servers,
            "x.test",
            80,
            true,
            false,
            Duration::from_millis(100),
            None,
        );
        assert!(r.is_err());
        assert!(t0.elapsed() < Duration::from_secs(5)); // timeout in effect
    }
}

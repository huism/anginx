//! # Proxy request/response header handling
//!
//! Mirrors the header-handling subset of nginx
//! `ngx_http_proxy_module.c`; the pure-logic layer of the relay
//! (buffered and streaming framings).
//!
//! Reference points (verified against vendor source):
//!
//! - Upstream request construction: `ngx_http_proxy_create_request` —
//!   HTTP/1.1 request line (`ngx_http_proxy_version_11`), the default
//!   header list `ngx_http_proxy_headers` (Host/Connection/
//!   Content-Length/TE/Keep-Alive/Expect/Upgrade), client header
//!   forwarding filter (headers->hash set exclusion), empty-value
//!   headers skipped (`val_len == 0 → continue`)
//! - `$proxy_host`: `ngx_http_proxy_set_vars` — host only on the
//!   default port (80), otherwise host:port
//! - Response hidden headers: `ngx_http_proxy_hide_headers`
//!   (Date/Server/X-Pad/X-Accel-*) + hop-by-hop/framing headers
//!   (Connection/Keep-Alive/TE/Transfer-Encoding/Upgrade/Trailer —
//!   the buffered relay re-frames by Content-Length; upstream TE is
//!   not passed through)
//!
//! ```
//! use ngx_http::proxy::{body_framing, proxy_host_header, BodyFraming};
//! use ngx_http::parse::{Method, ParsedHeader};
//!
//! assert_eq!(proxy_host_header("example.com", 80), "example.com");
//! assert_eq!(proxy_host_header("example.com", 8080), "example.com:8080");
//!
//! let h = |n: &[u8], v: &[u8]| ParsedHeader { name: n.to_vec(), value: v.to_vec(), invalid: false };
//! assert_eq!(
//!     body_framing(Method::Get, 200, &[h(b"content-length", b"5")]),
//!     BodyFraming::Length(5)
//! );
//! assert_eq!(body_framing(Method::Head, 200, &[]), BodyFraming::None);
//! ```

use crate::parse::{Method, ParsedHeader};

/// Client request headers excluded from forwarding (mirrors the key
/// set of ngx_http_proxy_headers: Host/Connection/Content-Length/
/// Transfer-Encoding are rebuilt by the proxy layer; TE/Keep-Alive/
/// Expect/Upgrade with empty values → not sent).
const EXCLUDED_REQUEST_HEADERS: [&str; 8] = [
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "te",
    "keep-alive",
    "expect",
    "upgrade",
];

/// Response-side hidden / non-pass-through headers (cf.
/// ngx_http_proxy_hide_headers + hop-by-hop/frame-header handling;
/// Date/Server are rebuilt by the local serialize step).
fn is_hidden_response_header(name: &[u8]) -> bool {
    matches!(
        name,
        b"date"
            | b"server"
            | b"x-pad"
            | b"x-accel-expires"
            | b"x-accel-redirect"
            | b"x-accel-limit-rate"
            | b"x-accel-buffering"
            | b"x-accel-charset"
            // hop-by-hop / framing headers (buffered forwarding re-frames by Content-Length)
            | b"connection"
            | b"keep-alive"
            | b"transfer-encoding"
            | b"te"
            | b"trailer"
            | b"upgrade"
            | b"proxy-connection"
    )
}

/// Compute `$proxy_host` (per ngx_http_proxy_set_vars: default port
/// 80 → host only; otherwise host:port).
pub fn proxy_host_header(host: &str, port: u16) -> String {
    if port == 80 {
        host.to_string()
    } else {
        format!("{}:{}", host, port)
    }
}

/// Build the upstream request (mirrors `ngx_http_proxy_create_request`).
///
/// - Request line: `{METHOD} {uri}[?args] HTTP/1.1` (always 1.1,
///   per ngx_http_proxy_version_11)
/// - Host: [`proxy_host_header`] (per the default header list's first
///   entry, `$proxy_host`)
/// - Client header forwarding: excluding the excluded set (per the
///   headers->hash filter); deviation: header names are
///   lowercase (the parser lowercases; nginx preserves the original
///   casing — HTTP header names are case-insensitive)
/// - `Connection: keep-alive` when the upstream keepalive pool is
///   enabled, otherwise `Connection: close` (per the default list;
///   upstream keepalive pooling is handled by the transport layer)
/// - Content-Length: only when the body is non-empty (per empty-value
///   header skipping)
/// - TE/Keep-Alive/Expect/Upgrade: not sent (per empty-value skip)
///
/// ```
/// use ngx_http::parse::{Method, ParsedHeader};
/// use ngx_http::proxy::build_proxy_request;
///
/// let req = build_proxy_request(
///     Method::Get,
///     b"/api/x",
///     None,
///     &[ParsedHeader { name: b"user-agent".to_vec(), value: b"ua".to_vec(), invalid: false }],
///     "backend",
///     b"",
///     false,
/// );
/// let s = String::from_utf8_lossy(&req);
/// assert!(s.starts_with("GET /api/x HTTP/1.1\r\nHost: backend\r\n"));
/// assert!(s.contains("user-agent: ua"));
/// assert!(s.contains("Connection: close"));
/// ```
pub fn build_proxy_request(
    method: Method,
    upstream_uri: &[u8],
    args: Option<&[u8]>,
    client_headers: &[ParsedHeader],
    proxy_host: &str,
    body: &[u8],
    keepalive: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + body.len());

    // request line
    out.extend_from_slice(method.as_str().as_bytes());
    out.push(b' ');
    out.extend_from_slice(upstream_uri);
    // cf. the documented proxy_pass semantics: when the URI carries a ? (including
    // variable-expansion products) the original request args are not passed through.
    // Deviation (intentional): a variables template without ? — nginx's
    // variables branch (ngx_http_proxy_create_request) uses the evaluated URI
    // verbatim and drops the original args; anginx keeps passing them through
    if let Some(args) = args {
        if !args.is_empty() && !upstream_uri.contains(&b'?') {
            out.push(b'?');
            out.extend_from_slice(args);
        }
    }
    out.extend_from_slice(b" HTTP/1.1\r\n");

    // Host (cf. the first entry of the default header list) — written
    // directly into the output buffer (no intermediate format! copy)
    out.extend_from_slice(b"Host: ");
    out.extend_from_slice(proxy_host.as_bytes());
    out.extend_from_slice(b"\r\n");

    // forwarded client headers (exclusion set)
    for h in client_headers {
        if h.invalid {
            continue;
        }
        let name = String::from_utf8_lossy(&h.name);
        if EXCLUDED_REQUEST_HEADERS.contains(&name.as_ref()) {
            continue;
        }
        out.extend_from_slice(&h.name);
        out.extend_from_slice(b": ");
        out.extend_from_slice(&h.value);
        out.extend_from_slice(b"\r\n");
    }

    // Connection (cf. the second entry of the default list; with upstream keepalive
    // enabled, send keep-alive — cf. the proxy_http_version 1.1 + cleared Connection
    // header keepalive configuration shape)
    if keepalive {
        out.extend_from_slice(b"Connection: keep-alive\r\n");
    } else {
        out.extend_from_slice(b"Connection: close\r\n");
    }

    // Content-Length: only when the body is non-empty (cf. the $proxy_internal_body_length
    // empty-value skip)
    if !body.is_empty() {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }

    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

/// Filter upstream response headers (per hide_headers + hop-by-hop;
/// invalid headers are dropped — per ignore_invalid_headers
/// semantics). Returns `(name, value)` pairs.
pub fn filter_response_headers(headers: &[ParsedHeader]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|h| !h.invalid && !is_hidden_response_header(&h.name))
        .map(|h| {
            (
                String::from_utf8_lossy(&h.name).into_owned(),
                String::from_utf8_lossy(&h.value).into_owned(),
            )
        })
        .collect()
}

/// Upstream response body framing decision (per RFC 7230 + nginx
/// header_only/1xx handling; a HEAD request gets no body from the
/// upstream).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFraming {
    /// No body (HEAD / 1xx / 204 / 304).
    None,
    /// `Content-Length: N`.
    Length(usize),
    /// chunked (decoded before relay).
    Chunked,
    /// Until connection close (1.0 without CL / unframed response).
    UntilClose,
}

/// Framing decision (`method` is the client request method — HEAD
/// means the upstream sends no body).
pub fn body_framing(method: Method, status: u16, headers: &[ParsedHeader]) -> BodyFraming {
    // cf. RFC 7230 §3.3 + nginx header_only: HEAD/1xx/204/304 have no body
    if method == Method::Head || (100..200).contains(&status) || status == 204 || status == 304 {
        return BodyFraming::None;
    }
    // TE: chunked takes precedence (cf. RFC: TE beats CL)
    if let Some(te) = find_header(headers, "transfer-encoding") {
        let v = String::from_utf8_lossy(te).to_lowercase();
        if v.contains("chunked") {
            return BodyFraming::Chunked;
        }
    }
    if let Some(cl) = find_header(headers, "content-length") {
        if let Ok(n) = std::str::from_utf8(cl)
            .map(|s| s.trim().parse::<usize>())
            .unwrap_or(Ok(0))
        {
            return BodyFraming::Length(n);
        }
    }
    BodyFraming::UntilClose
}

fn find_header<'a>(headers: &'a [ParsedHeader], name: &str) -> Option<&'a [u8]> {
    headers
        .iter()
        .find(|h| h.name == name.as_bytes())
        .map(|h| h.value.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(name: &[u8], value: &[u8]) -> ParsedHeader {
        ParsedHeader {
            name: name.to_vec(),
            value: value.to_vec(),
            invalid: false,
        }
    }

    #[test]
    fn proxy_host_header_port_rules() {
        // cf. ngx_http_proxy_set_vars: default port → host only
        assert_eq!(
            proxy_host_header("backend.internal", 80),
            "backend.internal"
        );
        assert_eq!(proxy_host_header("127.0.0.1", 8080), "127.0.0.1:8080");
        assert_eq!(proxy_host_header("[::1]", 80), "[::1]");
    }

    #[test]
    fn build_request_basic() {
        let headers = vec![
            hdr(b"host", b"client.example"),
            hdr(b"user-agent", b"curl/8.0"),
            hdr(b"accept", b"*/*"),
            hdr(b"connection", b"keep-alive"),
            hdr(b"content-length", b"5"),
            hdr(b"transfer-encoding", b"chunked"),
            hdr(b"te", b"trailers"),
            hdr(b"keep-alive", b"timeout=5"),
            hdr(b"expect", b"100-continue"),
            hdr(b"upgrade", b"h2c"),
            hdr(b"x-custom", b"v"),
        ];
        let req = build_proxy_request(
            Method::Get,
            b"/api/x",
            Some(b"a=1"),
            &headers,
            "backend.internal",
            b"",
            false,
        );
        let s = String::from_utf8_lossy(&req).into_owned();
        // request line: HTTP/1.1 + args
        assert!(s.starts_with("GET /api/x?a=1 HTTP/1.1\r\n"), "{}", s);
        // Host replaced with $proxy_host
        assert!(s.contains("Host: backend.internal\r\n"), "{}", s);
        // forwarded headers kept (lowercase casing — deviation)
        assert!(s.contains("user-agent: curl/8.0\r\n"), "{}", s);
        assert!(s.contains("accept: */*\r\n"), "{}", s);
        assert!(s.contains("x-custom: v\r\n"), "{}", s);
        // exclusion set not passed through
        assert!(!s.contains("client.example"), "{}", s);
        assert!(!s.contains("keep-alive: timeout"), "{}", s);
        assert!(!s.contains("te: trailers"), "{}", s);
        assert!(!s.contains("expect:"), "{}", s);
        assert!(!s.contains("upgrade:"), "{}", s);
        assert!(!s.contains("content-length: 5"), "{}", s);
        assert!(!s.contains("transfer-encoding"), "{}", s);
        // Connection: close (rebuilt by the proxy layer)
        assert!(s.contains("Connection: close\r\n"), "{}", s);
        // empty body → no Content-Length; the header block ends with a blank line
        assert!(s.ends_with("\r\n\r\n"), "{}", s);
    }

    #[test]
    fn build_request_with_body() {
        let req = build_proxy_request(
            Method::Post,
            b"/upload",
            None,
            &[],
            "127.0.0.1:9000",
            b"payload",
            false,
        );
        let s = String::from_utf8_lossy(&req).into_owned();
        assert!(s.starts_with("POST /upload HTTP/1.1\r\n"));
        assert!(s.contains("Host: 127.0.0.1:9000\r\n"));
        assert!(s.contains("Content-Length: 7\r\n"), "{}", s);
        assert!(s.ends_with("\r\n\r\npayload"), "{}", s);
    }

    #[test]
    fn build_request_keepalive() {
        let req = build_proxy_request(Method::Get, b"/x", None, &[], "h", b"", true);
        let s = String::from_utf8_lossy(&req).into_owned();
        assert!(s.contains("Connection: keep-alive\r\n"), "{}", s);
        assert!(!s.contains("Connection: close"), "{}", s);
    }

    #[test]
    fn build_request_no_args() {
        let req = build_proxy_request(Method::Head, b"/x", Some(b""), &[], "h", b"", false);
        let s = String::from_utf8_lossy(&req).into_owned();
        assert!(s.starts_with("HEAD /x HTTP/1.1\r\n"), "{}", s);
        assert!(!s.contains('?'));
    }

    #[test]
    fn filter_response_headers_rules() {
        let headers = vec![
            hdr(b"content-type", b"text/html"),
            hdr(b"date", b"Mon, 01 Jan 2024 00:00:00 GMT"),
            hdr(b"server", b"nginx/1.27.4"),
            hdr(b"connection", b"close"),
            hdr(b"transfer-encoding", b"chunked"),
            hdr(b"keep-alive", b"timeout=5"),
            hdr(b"x-accel-redirect", b"/internal"),
            hdr(b"x-pad", b"\r\n"),
            hdr(b"cache-control", b"no-cache"),
            hdr(b"etag", b"\"abc\""),
            hdr(b"bad header", b"v"), // invalid (name contains a space — the parser marks it invalid)
        ];
        let mut headers = headers;
        // manually mark invalid to simulate a parser product
        headers.last_mut().unwrap().invalid = true;

        let filtered = filter_response_headers(&headers);
        let names: Vec<&str> = filtered.iter().map(|(n, _)| n.as_str()).collect();
        // kept
        assert!(names.contains(&"content-type"));
        assert!(names.contains(&"cache-control"));
        assert!(names.contains(&"etag"));
        // hidden (Date/Server rebuilt locally; X-Accel-*/X-Pad hidden)
        assert!(!names.contains(&"date"));
        assert!(!names.contains(&"server"));
        assert!(!names.contains(&"x-accel-redirect"));
        assert!(!names.contains(&"x-pad"));
        // hop-by-hop/framing headers not passed through
        assert!(!names.contains(&"connection"));
        assert!(!names.contains(&"transfer-encoding"));
        assert!(!names.contains(&"keep-alive"));
        // invalid dropped; kept set = content-type/cache-control/etag
        assert_eq!(filtered.len(), 3);
    }

    #[test]
    fn body_framing_decisions() {
        // HEAD → no body
        assert_eq!(body_framing(Method::Head, 200, &[]), BodyFraming::None);
        // 1xx/204/304 → no body
        assert_eq!(body_framing(Method::Get, 100, &[]), BodyFraming::None);
        assert_eq!(body_framing(Method::Get, 204, &[]), BodyFraming::None);
        assert_eq!(body_framing(Method::Get, 304, &[]), BodyFraming::None);
        // CL
        let h = vec![hdr(b"content-length", b"42")];
        assert_eq!(body_framing(Method::Get, 200, &h), BodyFraming::Length(42));
        // chunked beats CL (cf. RFC)
        let h2 = vec![
            hdr(b"transfer-encoding", b"chunked"),
            hdr(b"content-length", b"42"),
        ];
        assert_eq!(body_framing(Method::Get, 200, &h2), BodyFraming::Chunked);
        // no framing → UntilClose
        assert_eq!(body_framing(Method::Get, 200, &[]), BodyFraming::UntilClose);
    }
}

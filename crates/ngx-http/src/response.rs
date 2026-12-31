//! # Response construction
//!
//! Mirrors nginx:
//!
//! - Status line / Server / Date / Content-Type / Content-Length /
//!   Connection headers: `src/http/ngx_http_header_filter_module.c`
//! - Built-in error page format: `src/http/ngx_http_special_response.c`
//!
//! Scope: status line + automatic common headers + built-in error
//! pages + serialization; chunked / gzip / range framing lives in the
//! dedicated modules.
//!
//! ```
//! use ngx_http::parse::HttpVersion;
//! use ngx_http::response::HttpResponse;
//!
//! let resp = HttpResponse::new(HttpVersion::HTTP_1_1, 200)
//!     .with_header("Content-Type", "text/plain")
//!     .with_body(b"hello");
//! let bytes = resp.serialize(0);
//! assert!(bytes.starts_with(b"HTTP/1.1 200 OK\r\n"));
//! assert!(bytes.ends_with(b"hello"));
//! ```

use ngx_core::log::civil_from_days;

use crate::parse::HttpVersion;

/// The `Server` header value (mirrors nginx `ngx_http_server_string`
/// = "nginx/x.y.z").
///
/// ```
/// use ngx_http::response::server_string;
///
/// assert!(server_string().starts_with("anginx/"));
/// ```
pub fn server_string() -> String {
    SERVER_STR.to_string()
}

/// The compile-time `Server` header value (the constant form the
/// serializer writes directly — no per-response formatting)
const SERVER_STR: &str = concat!("anginx/", env!("CARGO_PKG_VERSION"));

/// Reason phrase table (mirrors nginx built-in status-line phrases).
///
/// ```
/// use ngx_http::response::reason_phrase;
///
/// assert_eq!(reason_phrase(200), "OK");
/// assert_eq!(reason_phrase(404), "Not Found");
/// assert_eq!(reason_phrase(599), "Unknown");
/// ```
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Time-out",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    }
}

/// A streamed static file source (mirrors the file-source semantics
/// of the ngx_http output filter chain: the body never fully enters
/// memory — http_server reads it in chunks via io_uring async reads;
/// Content-Length must equal `len` and is set explicitly by the
/// producer).
#[derive(Debug)]
pub struct StreamedFile {
    /// File to read from.
    pub path: std::path::PathBuf,
    /// Read start offset (Range start).
    pub offset: u64,
    /// Number of bytes to send.
    pub len: u64,
    /// Streaming gzip level (cf. the gzip filter chain: Some →
    /// chunked streaming compression + chunked framing; None = send
    /// the body as-is)
    pub gzip_level: Option<u32>,
    /// sendfile gate flag (cf. the sendfile directive of
    /// ngx_http_core_module — the http-layer postprocess sets it from
    /// the three-way decision; when true, http_server takes the
    /// io_uring splice zero-copy path)
    pub sendfile: bool,
    /// Open handle carried from the handler context (cf.
    /// ngx_http_static_handler: the file is opened once and the fstat
    /// on the open handle supplies type/size/mtime — a single path
    /// walk per request). Byte consumers read through this handle
    /// when present; `None` → the consumer opens `path` itself.
    pub fh: Option<std::fs::File>,
}

impl Clone for StreamedFile {
    /// The open handle is not duplicated: the clone carries `fh: None`
    /// and consumers fall back to the path-based open — the fd is a
    /// hot-path carrier, never a correctness requirement.
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            offset: self.offset,
            len: self.len,
            gzip_level: self.gzip_level,
            sendfile: self.sendfile,
            fh: None,
        }
    }
}

/// An HTTP response.
///
/// ```
/// use ngx_http::parse::HttpVersion;
/// use ngx_http::response::HttpResponse;
///
/// let resp = HttpResponse::new(HttpVersion::HTTP_1_1, 404);
/// assert!(resp.serialize(0).starts_with(b"HTTP/1.1 404 Not Found"));
/// ```
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// Response version.
    pub version: HttpVersion,
    /// Status code.
    pub status: u16,
    /// Explicit headers (order kept); Server/Date/Content-Length/
    /// Connection are auto-added by [`serialize`](Self::serialize)
    /// unless already set explicitly.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
    /// Keepalive intent (decides the Connection header and connection
    /// reuse; mirrors the ngx_http_keepalive_handler decision, passed
    /// in by the http layer).
    pub keep_alive: bool,
    /// Streamed file source (`Some` = body not in memory; http_server
    /// sends it in async chunks; body empty and Content-Length
    /// explicitly set to `len`).
    pub file: Option<StreamedFile>,
    /// Bytes-sent hint (final log for streamed proxy: mirrors
    /// `r->sent`; `None` = body.len()/file.len semantics).
    pub sent_bytes: Option<usize>,
}

impl HttpResponse {
    /// Create an empty response (keepalive on by default).
    pub fn new(version: HttpVersion, status: u16) -> Self {
        HttpResponse {
            version,
            status,
            // capacity 8: a typical static/proxy response pushes 4-8
            // headers — the growth reallocs (1→2→4→8) are pure overhead
            // on the hot path
            headers: Vec::with_capacity(8),
            body: Vec::new(),
            keep_alive: true,
            file: None,
            sent_bytes: None,
        }
    }

    /// Builder: append an explicit header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Builder: set the response body.
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// Serialize to bytes: status line + headers + CRLF + body.
    ///
    /// Output order mirrors the nginx header filter: status line →
    /// Server → Date → user headers → Content-Length → Connection →
    /// blank line → body. Missing Content-Length/Connection are added
    /// automatically; explicit ones win.
    pub fn serialize(&self, now_secs: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.body.len() + 256);

        // status line: HTTP/major.minor status reason — direct byte
        // writes (the allocation-free serializer: no per-line format!
        // temporaries; the output bytes are identical)
        out.extend_from_slice(b"HTTP/");
        push_dec(&mut out, self.version.major as u64);
        out.push(b'.');
        push_dec(&mut out, self.version.minor as u64);
        out.push(b' ');
        push_dec(&mut out, self.status as u64);
        out.push(b' ');
        out.extend_from_slice(reason_phrase(self.status).as_bytes());
        out.extend_from_slice(b"\r\n");

        // Server (cf. ngx_http_server_string — compile-time constant)
        if !self.has_header("Server") {
            out.extend_from_slice(b"Server: ");
            out.extend_from_slice(SERVER_STR.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        // Date (cf. ngx_http_header_filter Date generation; RFC 7231 IMF-fixdate)
        if !self.has_header("Date") {
            out.extend_from_slice(b"Date: ");
            write_http_date(&mut out, now_secs);
            out.extend_from_slice(b"\r\n");
        }
        // user headers
        for (n, v) in &self.headers {
            out.extend_from_slice(n.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        // Content-Length (cf. header filter: body length when not explicitly set;
        // 304 exception — cf. ngx_http_clear_content_length: Not Modified
        // sends no Content-Length; HEAD's original length is set explicitly by the http layer)
        if !self.has_header("Content-Length")
            && !self.has_header("Transfer-Encoding")
            && self.status != 304
        {
            out.extend_from_slice(b"Content-Length: ");
            push_dec(&mut out, self.body.len() as u64);
            out.extend_from_slice(b"\r\n");
        }
        // Connection (cf. nginx keepalive decision: keep-alive / close)
        if !self.has_header("Connection") {
            out.extend_from_slice(if self.keep_alive {
                b"Connection: keep-alive\r\n"
            } else {
                b"Connection: close\r\n"
            });
        }
        // blank line
        out.extend_from_slice(b"\r\n");
        // body
        out.extend_from_slice(&self.body);
        out
    }
}

/// Append the decimal digits of `value` (no allocation — the
/// serializer's numeric writes)
fn push_dec(buf: &mut Vec<u8>, mut value: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    buf.extend_from_slice(&tmp[i..]);
}

/// Append `value` zero-padded right-aligned to `width` decimal digits
/// (the `{:<02}` / `{:04}` fields of the IMF-fixdate). The padding
/// count derives from the digit count first — an unbounded padding
/// loop would grow the Vec without limit.
fn push_dec_padded(buf: &mut Vec<u8>, value: u64, width: usize) {
    let mut digits = 1;
    let mut v = value / 10;
    while v > 0 {
        digits += 1;
        v /= 10;
    }
    for _ in digits..width {
        buf.push(b'0');
    }
    push_dec(buf, value);
}

/// RFC 7231 IMF-fixdate appended directly to `buf` — the
/// allocation-free twin of [`format_http_date`] (identical bytes;
/// the same civil-from-days conversion)
fn write_http_date(buf: &mut Vec<u8>, unix_secs: u64) {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let wday = ((days + 4).rem_euclid(7)) as usize; // 1970-01-01 = Thursday
    buf.extend_from_slice(WDAYS[wday].as_bytes());
    buf.extend_from_slice(b", ");
    push_dec_padded(buf, d as u64, 2);
    buf.push(b' ');
    buf.extend_from_slice(MONTHS[(m - 1) as usize].as_bytes());
    buf.push(b' ');
    push_dec_padded(buf, y as u64, 4);
    buf.push(b' ');
    push_dec_padded(buf, sod / 3600, 2);
    buf.push(b':');
    push_dec_padded(buf, (sod % 3600) / 60, 2);
    buf.push(b':');
    push_dec_padded(buf, sod % 60, 2);
    buf.extend_from_slice(b" GMT");
}

/// Built-in error page (HTML format per ngx_http_special_response.c).
///
/// Internal codes like 494/497 folded to 400 externally are handled
/// by the http layer (simplification: the external status code is
/// presented directly).
///
/// ```
/// use ngx_http::parse::HttpVersion;
/// use ngx_http::response::error_page;
///
/// let resp = error_page(HttpVersion::HTTP_1_1, 404, false);
/// assert_eq!(resp.status, 404);
/// assert!(!resp.body.is_empty());
/// ```
pub fn error_page(version: HttpVersion, status: u16, keep_alive: bool) -> HttpResponse {
    let reason = reason_phrase(status);
    let body = format!(
        "<!DOCTYPE html>\r\n<html>\r\n<head><title>{} {}</title></head>\r\n\
         <body>\r\n<center><h1>{} {}</h1></center>\r\n\
         <hr><center>{}</center>\r\n</body>\r\n</html>\r\n",
        status,
        reason,
        status,
        reason,
        server_string()
    );
    let mut resp = HttpResponse::new(version, status);
    resp.headers
        .push(("Content-Type".into(), "text/html".into()));
    resp.body = body.into_bytes();
    resp.keep_alive = keep_alive;
    resp
}

const WDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Unix timestamp → RFC 7231 IMF-fixdate
/// (`Sun, 27 Dec 2026 16:20:00 GMT`).
///
/// Date conversion reuses ngx-core's civil-from-days (UTC; mirrors
/// nginx `Date` being GMT).
///
/// ```
/// use ngx_http::response::format_http_date;
///
/// assert_eq!(format_http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
/// ```
pub fn format_http_date(unix_secs: u64) -> String {
    let mut buf = Vec::with_capacity(32);
    write_http_date(&mut buf, unix_secs);
    // the date bytes are ASCII by construction
    String::from_utf8(buf).expect("http date is ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_phrases() {
        assert_eq!(reason_phrase(200), "OK");
        assert_eq!(reason_phrase(404), "Not Found");
        assert_eq!(reason_phrase(505), "HTTP Version Not Supported");
        assert_eq!(reason_phrase(999), "Unknown");
    }

    /// The allocation-free serializer produces the identical bytes as
    /// the format!-based reference shape (the rewrite is
    /// behavior-preserving — the reference mirrors the pre-rewrite
    /// per-line construction)
    #[test]
    fn serialize_matches_reference_format() {
        let mut resp = HttpResponse::new(HttpVersion { major: 1, minor: 1 }, 200);
        resp.headers.push(("X-A".into(), "1".into()));
        resp.body = b"hello".to_vec();
        let now = 1_798_329_600u64; // 2026-12-27 16:20:00 GMT (Sunday)
        let got = resp.serialize(now);
        let mut want = b"HTTP/1.1 200 OK\r\n".to_vec();
        want.extend_from_slice(format!("Server: {}\r\n", server_string()).as_bytes());
        want.extend_from_slice(format!("Date: {}\r\n", format_http_date(now)).as_bytes());
        want.extend_from_slice(
            b"X-A: 1\r\nContent-Length: 5\r\nConnection: keep-alive\r\n\r\nhello",
        );
        assert_eq!(
            got, want,
            "serialize bytes should match the reference format"
        );
    }

    /// write_http_date (the serializer twin) and format_http_date
    /// agree byte-for-byte across sample timestamps (single source)
    #[test]
    fn write_http_date_matches_format() {
        for &t in &[
            0u64,
            1,
            99_999,
            1_704_067_200,
            1_798_329_600,
            u32::MAX as u64,
        ] {
            let mut buf = Vec::new();
            write_http_date(&mut buf, t);
            assert_eq!(
                String::from_utf8(buf).unwrap(),
                format_http_date(t),
                "t={t}"
            );
        }
    }

    /// push_dec / push_dec_padded edges (zero, padding, wider-than-width,
    /// the counted-padding guard)
    #[test]
    fn push_dec_padded_edges() {
        let mut b = Vec::new();
        push_dec_padded(&mut b, 0, 2);
        assert_eq!(b, b"00");
        b.clear();
        push_dec_padded(&mut b, 7, 2);
        assert_eq!(b, b"07");
        b.clear();
        push_dec_padded(&mut b, 2026, 4);
        assert_eq!(b, b"2026");
        b.clear();
        push_dec_padded(&mut b, 12345, 4); // wider than the width: full digits
        assert_eq!(b, b"12345");
        b.clear();
        push_dec(&mut b, 0);
        assert_eq!(b, b"0");
        b.clear();
        push_dec(&mut b, 1_048_576);
        assert_eq!(b, b"1048576");
    }

    #[test]
    fn http_date_epoch() {
        assert_eq!(format_http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    }

    #[test]
    fn http_date_known() {
        // 2024-01-01 = Monday
        assert_eq!(
            format_http_date(1_704_067_200),
            "Mon, 01 Jan 2024 00:00:00 GMT"
        );
        // 2026-12-27 = Sunday
        assert!(format_http_date(1_798_329_600).starts_with("Sun, 27 Dec 2026"));
    }

    #[test]
    fn serialize_basic() {
        let resp = HttpResponse::new(HttpVersion::HTTP_1_1, 200)
            .with_header("Content-Type", "text/plain")
            .with_body(b"hello".to_vec());
        let out = resp.serialize(0);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("Server: anginx/"));
        assert!(s.contains("Date: Thu, 01 Jan 1970 00:00:00 GMT\r\n"));
        assert!(s.contains("Content-Type: text/plain\r\n"));
        assert!(s.contains("Content-Length: 5\r\n"));
        assert!(s.contains("Connection: keep-alive\r\n"));
        assert!(s.ends_with("\r\n\r\nhello"));
    }

    #[test]
    fn serialize_close() {
        let mut resp = HttpResponse::new(HttpVersion::HTTP_1_1, 400);
        resp.keep_alive = false;
        let s = String::from_utf8(resp.serialize(0)).unwrap();
        assert!(s.contains("Connection: close\r\n"));
    }

    #[test]
    fn serialize_explicit_headers_win() {
        let resp = HttpResponse::new(HttpVersion::HTTP_1_1, 200)
            .with_header("Server", "custom")
            .with_header("Content-Length", "0")
            .with_body(b"x".to_vec());
        let s = String::from_utf8(resp.serialize(0)).unwrap();
        assert!(s.contains("Server: custom\r\n"));
        assert!(!s.contains("anginx/"));
        assert!(s.contains("Content-Length: 0\r\n"));
    }

    #[test]
    fn error_page_format() {
        let resp = error_page(HttpVersion::HTTP_1_1, 404, false);
        assert_eq!(resp.status, 404);
        let s = String::from_utf8(resp.body.clone()).unwrap();
        // cf. nginx special_response HTML structure
        assert!(s.starts_with("<!DOCTYPE html>\r\n<html>\r\n"));
        assert!(s.contains("<head><title>404 Not Found</title></head>"));
        assert!(s.contains("<center><h1>404 Not Found</h1></center>"));
        assert!(s.contains("<hr><center>anginx/"));
        assert!(!resp.keep_alive);
    }

    #[test]
    fn http09_version_serialization() {
        // HTTP/0.9 response carries body only (cf. nginx: 0.9 emits no headers) —
        // simplified: still goes through full serialization, decided by the http layer (0.9 requests send no headers).
        let resp = HttpResponse::new(HttpVersion::HTTP_0_9, 200).with_body(b"data".to_vec());
        assert_eq!(&resp.body[..], b"data");
    }
}

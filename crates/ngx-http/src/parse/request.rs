//! # Composite request parser: request line → headers pipeline
//!
//! Mirrors the driving flow of nginx `ngx_http_process_request_line`
//! → `ngx_http_process_request_headers`: once the request line
//! completes inside the same read buffer, the remaining bytes go
//! straight to header parsing (handoff via
//! [`RequestLineParser::feed_progress`]'s consumed-byte progress).
//!
//! Design decisions:
//! - invalid header filtering (`ignore_invalid_headers on` default
//!   semantics: silently dropped, per the check before
//!   process_request_header)
//! - **pipelining not supported** (data after `Done` belongs to the
//!   next request; in keepalive scenarios the client waits for the
//!   response — nginx's pipelining queue is left for later)

use super::headers::{HeaderError, HeadersParser, ParsedHeader};
use super::request_line::{FeedResult, ParseError, RequestLine, RequestLineParser};

/// A fully parsed request.
///
/// ```
/// use ngx_http::parse::{RequestFeed, RequestParser};
///
/// let mut p = RequestParser::new();
/// match p.feed(b"GET / HTTP/1.1\r\nHost: a\r\nUser-Agent: u\r\n\r\n") {
///     RequestFeed::Done(req) => {
///         assert_eq!(req.header("host"), Some(&b"a"[..]));
///         assert!(!req.has_duplicate("host"));
///         assert_eq!(req.headers.len(), 2);
///     }
///     other => panic!("{:?}", other),
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRequest {
    /// The parsed request line.
    pub line: RequestLine,
    /// Header list with invalid entries filtered out (order kept).
    pub headers: Vec<ParsedHeader>,
}

impl ParsedRequest {
    /// First header value by name (case-insensitive; stored names are
    /// lowercased).
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers
            .iter()
            .find(|h| h.name == name.as_bytes())
            .map(|h| h.value.as_slice())
    }

    /// Whether the header appears more than once (uniqueness checks).
    pub fn has_duplicate(&self, name: &str) -> bool {
        let mut count = 0;
        for h in &self.headers {
            if h.name == name.as_bytes() {
                count += 1;
                if count > 1 {
                    return true;
                }
            }
        }
        false
    }
}

/// Request parse error (line or header phase).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// Error in the request line phase.
    Line(ParseError),
    /// Error in the header phase.
    Header(HeaderError),
}

/// Result of feeding bytes to the composite parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestFeed {
    /// More data needed.
    NeedMore,
    /// The whole request (line + headers) is complete.
    Done(ParsedRequest),
    /// Parse error.
    Err(RequestError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Line,
    Headers,
    Finished,
    Failed,
}

/// Incremental composite parser driving request line → headers.
pub struct RequestParser {
    rl: RequestLineParser,
    hdr: HeadersParser,
    line: Option<RequestLine>,
    headers: Vec<ParsedHeader>,
    phase: Phase,
}

impl Default for RequestParser {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestParser {
    /// Idle detection (mirrors the idle semantics of
    /// `ngx_close_idle_connections`: parser reset after the request
    /// cycle, no request-line bytes received yet). Used during QUIT
    /// draining to identify keepalive connections "waiting for the
    /// next request".
    pub fn is_idle(&self) -> bool {
        matches!(self.phase, Phase::Line)
            && self.line.is_none()
            && self.headers.is_empty()
            && self.rl.is_idle()
    }

    /// Create a fresh parser.
    pub fn new() -> Self {
        RequestParser {
            rl: RequestLineParser::new(),
            hdr: HeadersParser::new(),
            line: None,
            headers: Vec::new(),
            phase: Phase::Line,
        }
    }

    /// Reset the pipeline for the next request cycle while keeping the
    /// internal buffer capacity (cf. the per-request-cycle rebuild of
    /// `ngx_http_set_keepalive`: semantically a fresh parser, but the
    /// line/header buffers are reused across cycles instead of being
    /// reallocated per request).
    pub fn reset(&mut self) {
        self.rl.reset();
        self.hdr.reset();
        self.line = None;
        self.headers.clear();
        self.phase = Phase::Line;
    }

    /// Feed data incrementally (mirrors the nginx request handling
    /// driver loop).
    pub fn feed(&mut self, data: &[u8]) -> RequestFeed {
        self.feed_progress(data).0
    }

    /// Same as [`feed`](Self::feed), but also returns the number of
    /// **consumed bytes**: on `Done` this is the end offset of the
    /// request line + empty line (subsequent bytes belong to the
    /// request body — body discard uses this offset to separate
    /// headers from body; mirrors nginx advancing `b->pos` after a
    /// single parse call).
    pub fn feed_progress(&mut self, data: &[u8]) -> (RequestFeed, usize) {
        match self.phase {
            Phase::Line => {
                let (res, consumed) = self.rl.feed_progress(data);
                match res {
                    FeedResult::NeedMore => (RequestFeed::NeedMore, consumed),
                    FeedResult::Complete(line) => {
                        // HTTP/0.9: no header phase; the request completes when the request line does
                        // (cf. the nginx process_request_line 0.9 branch:
                        // goes straight to the read handler, no header parsing)
                        if line.version.is_09() {
                            self.phase = Phase::Finished;
                            return (
                                RequestFeed::Done(ParsedRequest {
                                    line,
                                    headers: Vec::new(),
                                }),
                                consumed,
                            );
                        }
                        self.line = Some(line);
                        self.phase = Phase::Headers;
                        // the remaining bytes of the same chunk go to header parsing
                        if consumed < data.len() {
                            let (feed, hc) = self.feed_headers(&data[consumed..]);
                            (feed, consumed + hc)
                        } else {
                            (RequestFeed::NeedMore, consumed)
                        }
                    }
                    FeedResult::Error(e) => {
                        self.phase = Phase::Failed;
                        (RequestFeed::Err(RequestError::Line(e)), consumed)
                    }
                }
            }
            Phase::Headers => {
                let (feed, hc) = self.feed_headers(data);
                (feed, hc)
            }
            // defensive: no feeding after Finished/Failed (the http layer resets the parser;
            // the body phase is intercepted by the http layer before feeding)
            Phase::Finished | Phase::Failed => (RequestFeed::NeedMore, data.len()),
        }
    }

    fn feed_headers(&mut self, data: &[u8]) -> (RequestFeed, usize) {
        match self.hdr.feed_progress(data) {
            (super::headers::HeadersFeed::NeedMore, consumed) => (RequestFeed::NeedMore, consumed),
            (super::headers::HeadersFeed::Progress { headers, done }, consumed) => {
                // ignore_invalid_headers on (default): invalid lines silently dropped
                for h in headers {
                    if !h.invalid {
                        self.headers.push(h);
                    }
                }
                if done {
                    self.phase = Phase::Finished;
                    (
                        RequestFeed::Done(ParsedRequest {
                            line: self.line.take().expect("请求行先于 header 完成"),
                            headers: std::mem::take(&mut self.headers),
                        }),
                        consumed,
                    )
                } else {
                    (RequestFeed::NeedMore, consumed)
                }
            }
            (super::headers::HeadersFeed::Error(e), consumed) => {
                self.phase = Phase::Failed;
                (RequestFeed::Err(RequestError::Header(e)), consumed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::request_line::{HttpVersion, Method};
    use super::*;

    fn parse_all(data: &[u8]) -> ParsedRequest {
        let mut p = RequestParser::new();
        match p.feed(data) {
            RequestFeed::Done(r) => r,
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn single_chunk_full_request() {
        // request line + headers + blank line all in one chunk (consumed-progress handoff check)
        let req =
            parse_all(b"GET /index.html HTTP/1.1\r\nHost: example.com\r\nAccept: */*\r\n\r\n");
        assert_eq!(req.line.method, Method::Get);
        assert_eq!(req.line.uri, b"/index.html");
        assert_eq!(req.line.version, HttpVersion::HTTP_1_1);
        assert_eq!(req.headers.len(), 2);
        assert_eq!(req.header("host").unwrap(), b"example.com");
        assert_eq!(req.header("accept").unwrap(), b"*/*");
    }

    #[test]
    fn request_line_spans_chunks_with_headers_in_last() {
        // request line across chunks; headers all in the last chunk
        let mut p = RequestParser::new();
        assert_eq!(p.feed(b"GET /a"), RequestFeed::NeedMore);
        assert_eq!(p.feed(b" HTTP/1.1\r\nHost: h\r\n"), RequestFeed::NeedMore);
        match p.feed(b"\r\n") {
            RequestFeed::Done(r) => {
                assert_eq!(r.line.uri, b"/a");
                assert_eq!(r.header("host").unwrap(), b"h");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn invalid_headers_filtered() {
        // ignore_invalid_headers on: invalid lines silently dropped
        let req = parse_all(b"GET / HTTP/1.1\r\nBad_Header: v\r\nHost: ok\r\n\r\n");
        assert_eq!(req.headers.len(), 1);
        assert_eq!(req.header("host").unwrap(), b"ok");
    }

    #[test]
    fn duplicate_detection() {
        let req = parse_all(b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n");
        assert!(req.has_duplicate("host"));
        let req2 = parse_all(b"GET / HTTP/1.1\r\nHost: a\r\nAccept: b\r\n\r\n");
        assert!(!req2.has_duplicate("host"));
    }

    #[test]
    fn error_propagation() {
        let mut p = RequestParser::new();
        assert_eq!(
            p.feed(b"bad method / HTTP/1.1\r\n"),
            RequestFeed::Err(RequestError::Line(ParseError::InvalidMethod))
        );
    }

    #[test]
    fn header_error_propagation() {
        let mut p = RequestParser::new();
        // control-char header → InvalidHeader
        assert_eq!(
            p.feed(b"GET / HTTP/1.1\r\nA\x01B: v\r\n"),
            RequestFeed::Err(RequestError::Header(HeaderError::InvalidHeader))
        );
    }

    #[test]
    fn feed_progress_body_offset() {
        // request line + headers + blank line + body start in the same chunk:
        // at Done, consumed = the end of the blank line (following bytes belong to the body — cf.
        // the nginx b->pos advance semantics after a single parse call)
        let mut p = RequestParser::new();
        let full = b"GET /a HTTP/1.1\r\nHost: h\r\n\r\nbody...";
        let headers_end = b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n".len();
        let (feed, consumed) = p.feed_progress(full);
        match feed {
            RequestFeed::Done(_) => {}
            other => panic!("意外: {:?}", other),
        }
        assert_eq!(consumed, headers_end);

        // across chunks: while the header is incomplete, consumed = absorbed bytes
        let mut p2 = RequestParser::new();
        let (feed2, c2) = p2.feed_progress(b"GET /a HT");
        assert_eq!(feed2, RequestFeed::NeedMore);
        assert_eq!(c2, b"GET /a HT".len());
    }

    #[test]
    fn http09_no_header_phase() {
        // HTTP/0.9: the request completes when the request line does (no header phase)
        let req = parse_all(b"GET /index.html\r\n");
        assert_eq!(req.line.method, Method::Get);
        assert_eq!(req.line.uri, b"/index.html");
        assert_eq!(req.line.version, HttpVersion::HTTP_0_9);
        assert!(req.headers.is_empty());

        // 0.9 non-GET → InvalidMethod (cf. the done_09 400 semantics)
        let mut p = RequestParser::new();
        assert_eq!(
            p.feed(b"POST /x\r\n"),
            RequestFeed::Err(RequestError::Line(ParseError::InvalidMethod))
        );
    }

    #[test]
    fn byte_by_byte_full_request() {
        // byte-by-byte feeding (extreme chunking)
        let full = b"POST /x?a=1 HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n";
        let mut p = RequestParser::new();
        let mut result = None;
        for &b in full {
            match p.feed(&[b]) {
                RequestFeed::NeedMore => continue,
                other => {
                    result = Some(other);
                    break;
                }
            }
        }
        match result.unwrap() {
            RequestFeed::Done(r) => {
                assert_eq!(r.line.method, Method::Post);
                assert_eq!(r.line.args.as_deref(), Some(&b"a=1"[..]));
                assert_eq!(r.header("content-length").unwrap(), b"0");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    /// is_idle: a fresh parser is idle; non-idle once request-line
    /// bytes arrive (QUIT drain idle check, mirrors
    /// ngx_close_idle_connections).
    #[test]
    fn parser_idle_detection() {
        let mut p = RequestParser::new();
        assert!(p.is_idle(), "新建解析器应空闲");
        p.feed(b"GET ");
        assert!(!p.is_idle(), "部分请求行应非空闲");
        let mut q = RequestParser::new();
        let _ = q.feed(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(!q.is_idle(), "完成请求后（未重建）非空闲");
        // idle restored after the keepalive transition rebuild
        let r = RequestParser::new();
        assert!(r.is_idle());
    }

    /// reset: the keepalive transition rebuild — state resets like a
    /// fresh parser (partial and completed cycles alike), so the next
    /// request parses identically.
    #[test]
    fn reset_after_partial_and_completed_cycles() {
        // partial cycle: mid-request-line bytes are discarded
        let mut p = RequestParser::new();
        p.feed(b"GET /a HT");
        p.reset();
        assert!(p.is_idle(), "reset 后应空闲");
        match p.feed(b"GET /x HTTP/1.1\r\nHost: h\r\n\r\n") {
            RequestFeed::Done(r) => {
                assert_eq!(r.line.uri, b"/x");
                assert_eq!(r.header("host").unwrap(), b"h");
                assert_eq!(r.headers.len(), 1);
            }
            other => panic!("意外: {:?}", other),
        }

        // completed cycle: the pipeline returns to idle (the next
        // request on the same connection parses cleanly)
        let mut q = RequestParser::new();
        let _ = q.feed(b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n");
        q.reset();
        assert!(q.is_idle(), "完成请求后 reset 应恢复空闲");
        match q.feed(b"GET /b HTTP/1.1\r\nA: 1\r\n\r\n") {
            RequestFeed::Done(r) => {
                assert_eq!(r.line.uri, b"/b");
                assert_eq!(r.headers.len(), 1);
            }
            other => panic!("意外: {:?}", other),
        }

        // args do not leak across cycles (a no-args request reports None)
        let mut s = RequestParser::new();
        let _ = s.feed(b"GET /a?x=1 HTTP/1.1\r\n\r\n");
        s.reset();
        match s.feed(b"GET /b HTTP/1.1\r\n\r\n") {
            RequestFeed::Done(r) => assert_eq!(r.line.args, None),
            other => panic!("意外: {:?}", other),
        }
    }
}

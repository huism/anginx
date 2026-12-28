//! # Request line parsing state machine
//!
//! Mirrors nginx `ngx_http_parse_request_line`
//! (src/http/ngx_http_parse.c).
//!
//! # Semantic highlights (verified against vendor 1.27.4 source)
//!
//! - First character must be `[A-Z_-]` (**uppercase**; lowercase
//!   methods → 400, per the sw_start check)
//! - The method is matched by length + name at the space (16
//!   methods); no match → 400
//! - The URI must start with `/` (path form); absolute-URI (scheme
//!   form) is unsupported → 400 (TODO: complete the sw_schema state
//!   family)
//! - Version matching is character-by-character: `HTTP/` + major
//!   first digit 1-9 (>1 → **505**; '0' → 400) + `.` + minor digits
//!   (cumulative >99 → 400); any mismatch during matching → 400
//! - HTTP/0.9 = the no-version form (CR/LF directly after the URI),
//!   and the method must be GET
//! - Line ending: LF required after CR; a lone LF is tolerated (per
//!   sw_almost_done / goto done)
//! - Line length > [`MAX_HEADER_LINE`] (mirrors
//!   large_client_header_buffers.size, default 8192) → 414
//!
//! ```
//! use ngx_http::parse::{FeedResult, ParseError, RequestLineParser};
//!
//! let mut p = RequestLineParser::new();
//! // lowercase method → 400
//! assert!(matches!(p.feed(b"get / HTTP/1.1\r\n"),
//!                  FeedResult::Error(ParseError::InvalidMethod)));
//! ```

/// Mirrors the nginx `large_client_header_buffers` default size
/// (8192). Lines longer than this yield [`ParseError::TooLongLine`]
/// (HTTP 414).
pub const MAX_HEADER_LINE: usize = 8192;

/// HTTP methods — the 16-method NGX_HTTP_* set from
/// ngx_http_core_module.h.
///
/// ```
/// use ngx_http::parse::Method;
///
/// assert_eq!(Method::parse(b"GET"), Some(Method::Get));
/// assert_eq!(Method::Get.as_str(), "GET");
/// assert_eq!(Method::parse(b"BREW"), None);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Put,
    Post,
    Head,
    Copy,
    Move,
    Lock,
    Mkcol,
    Patch,
    Trace,
    Delete,
    Unlock,
    Options,
    Connect,
    Propfind,
    Proppatch,
}

impl Method {
    /// The uppercase wire name of the method.
    pub fn as_str(&self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Put => "PUT",
            Method::Post => "POST",
            Method::Head => "HEAD",
            Method::Copy => "COPY",
            Method::Move => "MOVE",
            Method::Lock => "LOCK",
            Method::Mkcol => "MKCOL",
            Method::Patch => "PATCH",
            Method::Trace => "TRACE",
            Method::Delete => "DELETE",
            Method::Unlock => "UNLOCK",
            Method::Options => "OPTIONS",
            Method::Connect => "CONNECT",
            Method::Propfind => "PROPFIND",
            Method::Proppatch => "PROPPATCH",
        }
    }

    /// Match a method name by bytes (mirrors the length-dispatched
    /// `ngx_str3_cmp` family). Case-sensitive, as on the wire.
    pub fn parse(name: &[u8]) -> Option<Method> {
        Some(match name {
            b"GET" => Method::Get,
            b"PUT" => Method::Put,
            b"POST" => Method::Post,
            b"HEAD" => Method::Head,
            b"COPY" => Method::Copy,
            b"MOVE" => Method::Move,
            b"LOCK" => Method::Lock,
            b"MKCOL" => Method::Mkcol,
            b"PATCH" => Method::Patch,
            b"TRACE" => Method::Trace,
            b"DELETE" => Method::Delete,
            b"UNLOCK" => Method::Unlock,
            b"OPTIONS" => Method::Options,
            b"CONNECT" => Method::Connect,
            b"PROPFIND" => Method::Propfind,
            b"PROPPATCH" => Method::Proppatch,
            _ => return None,
        })
    }
}

/// HTTP version (mirrors nginx `http_major`/`http_minor`).
///
/// ```
/// use ngx_http::parse::HttpVersion;
///
/// assert!(HttpVersion::HTTP_1_1.major == 1);
/// assert!(HttpVersion::HTTP_0_9.is_09());
/// assert!(!HttpVersion::HTTP_1_0.is_09());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpVersion {
    /// Major version number.
    pub major: u8,
    /// Minor version number.
    pub minor: u8,
}

impl HttpVersion {
    /// HTTP/0.9.
    pub const HTTP_0_9: HttpVersion = HttpVersion { major: 0, minor: 9 };
    /// HTTP/1.0.
    pub const HTTP_1_0: HttpVersion = HttpVersion { major: 1, minor: 0 };
    /// HTTP/1.1.
    pub const HTTP_1_1: HttpVersion = HttpVersion { major: 1, minor: 1 };

    /// Whether this is HTTP/0.9 (mirrors `r->http_version == 9`).
    pub fn is_09(&self) -> bool {
        self.major == 0 && self.minor == 9
    }
}

/// URI character-class markers (mirrors nginx complex_uri /
/// quoted_uri / plus_in_uri). The normalization layer ([`crate::uri`])
/// uses them to decide the copy+decode path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UriFlags {
    /// Contains `.` or `#` (path normalization / fragment cut needed).
    pub complex: bool,
    /// Contains `%` (percent-decoding needed).
    pub quoted: bool,
    /// Contains `+`.
    pub plus: bool,
}

/// A fully parsed request line.
///
/// ```
/// use ngx_http::parse::{FeedResult, RequestLineParser};
///
/// let mut p = RequestLineParser::new();
/// match p.feed(b"GET /a/b%20c?q=1 HTTP/1.1\r\n") {
///     FeedResult::Complete(line) => {
///         assert_eq!(line.uri, b"/a/b%20c");
///         assert_eq!(line.args.as_deref(), Some(&b"q=1"[..]));
///         assert!(line.uri_flags.quoted);
///     }
///     other => panic!("unexpected: {:?}", other),
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestLine {
    /// Parsed method.
    pub method: Method,
    /// Raw URI bytes (including the leading `/`; pre-normalization).
    pub uri: Vec<u8>,
    /// Query string after `?` (`None` without `?`; `Some(empty)` for
    /// a bare `?`).
    pub args: Option<Vec<u8>>,
    /// Parsed version.
    pub version: HttpVersion,
    /// Character-class markers collected during parsing.
    pub uri_flags: UriFlags,
}

/// Parse errors (mapped to HTTP status codes by the http layer; see
/// section 3 of docs/research/nginx-http-parsing.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// Invalid method/request (→ 400).
    InvalidMethod,
    /// Invalid request (→ 400).
    InvalidRequest,
    /// Invalid version (→ 505).
    InvalidVersion,
    /// Line too long (→ 414).
    TooLongLine,
}

/// Result of feeding bytes to the parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedResult {
    /// More data needed (mirrors NGX_AGAIN).
    NeedMore,
    /// The request line is complete.
    Complete(RequestLine),
    /// Parse error (mirrors the NGX_HTTP_PARSE_* error codes).
    Error(ParseError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Method,
    UriSpace,
    Uri,
    Args,
    VersionSpace,
    /// Char-by-char match progress for "HTTP/" (0=expect 'T',
    /// 1=expect 'T', 2=expect 'P', 3=expect '/')
    Http(u8),
    MajorFirst,
    Major,
    MinorFirst,
    Minor,
    SpacesAfterDigit,
    /// CR received, waiting for LF (cf. sw_almost_done)
    Cr,
}

enum StepResult {
    Continue,
    Err(ParseError),
    Done(RequestLine),
}

/// Incremental request line parser (see the [module docs](self) for
/// the exact semantic rules).
pub struct RequestLineParser {
    state: State,
    method: Vec<u8>,
    method_enum: Option<Method>,
    uri: Vec<u8>,
    args: Option<Vec<u8>>,
    uri_flags: UriFlags,
    /// Whether the previous character was `/` (cf. the nginx
    /// sw_after_slash_in_uri state: only a leading-in-segment `.`/`/`
    /// triggers the complex_uri flag; a `.` mid-segment merely sets
    /// uri_ext)
    after_slash: bool,
    major: u8,
    minor: u8,
    /// No-version-string path (HTTP/0.9) flag
    is_09: bool,
    line_len: usize,
    done: bool,
}

impl Default for RequestLineParser {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestLineParser {
    /// Idle heuristic (no bytes received and not finished; used to
    /// identify idle connections during QUIT draining — mirrors
    /// `ngx_close_idle_connections`).
    pub fn is_idle(&self) -> bool {
        self.line_len == 0 && !self.done
    }

    /// Create a fresh parser.
    ///
    /// ```
    /// use ngx_http::parse::{FeedResult, RequestLineParser};
    ///
    /// let mut p = RequestLineParser::new();
    /// assert!(p.is_idle());
    /// assert!(matches!(p.feed(b"GET /"), FeedResult::NeedMore));
    /// assert!(!p.is_idle());
    /// ```
    pub fn new() -> Self {
        RequestLineParser {
            state: State::Start,
            method: Vec::with_capacity(16),
            method_enum: None,
            uri: Vec::new(),
            args: None,
            uri_flags: UriFlags::default(),
            after_slash: false,
            major: 0,
            minor: 0,
            is_09: false,
            line_len: 0,
            done: false,
        }
    }

    /// Feed data incrementally (mirrors repeated
    /// `ngx_http_parse_request_line(r, b)` calls). Any byte boundary
    /// may split the line.
    ///
    /// Feeding after completion returns `Error(InvalidRequest)`
    /// (defensive; normal callers reset the parser after `Complete`
    /// for the next keepalive request).
    ///
    /// ```
    /// use ngx_http::parse::{FeedResult, Method, RequestLineParser};
    ///
    /// let mut p = RequestLineParser::new();
    /// // Split across arbitrary boundaries
    /// assert!(matches!(p.feed(b"GE"), FeedResult::NeedMore));
    /// assert!(matches!(p.feed(b"T /x HT"), FeedResult::NeedMore));
    /// match p.feed(b"TP/1.1\r\n") {
    ///     FeedResult::Complete(l) => assert_eq!(l.method, Method::Get),
    ///     other => panic!("{:?}", other),
    /// }
    /// ```
    pub fn feed(&mut self, data: &[u8]) -> FeedResult {
        self.feed_progress(data).0
    }

    /// Same as [`feed`](Self::feed), but also returns the number of
    /// **consumed bytes** (on completion: the request-line end offset,
    /// including the line terminator). The composite parser
    /// ([`super::RequestParser`]) uses it to hand the remainder of
    /// the same chunk to header parsing — mirroring nginx advancing
    /// `b->pos` after a single `ngx_http_parse_request_line` call.
    pub fn feed_progress(&mut self, data: &[u8]) -> (FeedResult, usize) {
        if self.done {
            return (FeedResult::Error(ParseError::InvalidRequest), 0);
        }
        for (i, &b) in data.iter().enumerate() {
            self.line_len += 1;
            if self.line_len > MAX_HEADER_LINE {
                self.done = true;
                return (FeedResult::Error(ParseError::TooLongLine), i + 1);
            }
            match self.step(b) {
                StepResult::Continue => {}
                StepResult::Err(e) => {
                    self.done = true;
                    return (FeedResult::Error(e), i + 1);
                }
                StepResult::Done(line) => {
                    self.done = true;
                    return (FeedResult::Complete(line), i + 1);
                }
            }
        }
        (FeedResult::NeedMore, data.len())
    }

    fn step(&mut self, ch: u8) -> StepResult {
        match self.state {
            State::Start => {
                // 对照 sw_start：行首 CR/LF 容忍；首字符 [A-Z_-]（大写）
                if ch == b'\r' || ch == b'\n' {
                    return StepResult::Continue;
                }
                if ch.is_ascii_uppercase() || ch == b'_' || ch == b'-' {
                    self.method.push(ch);
                    self.state = State::Method;
                    StepResult::Continue
                } else {
                    StepResult::Err(ParseError::InvalidMethod)
                }
            }
            State::Method => {
                if ch == b' ' {
                    // 对照 sw_method：长度 3-9 + 名字匹配
                    if self.method.len() < 3 || self.method.len() > 9 {
                        return StepResult::Err(ParseError::InvalidMethod);
                    }
                    match Method::parse(&self.method) {
                        Some(m) => {
                            self.method_enum = Some(m);
                            self.state = State::UriSpace;
                            StepResult::Continue
                        }
                        None => StepResult::Err(ParseError::InvalidMethod),
                    }
                } else {
                    self.method.push(ch);
                    StepResult::Continue
                }
            }
            State::UriSpace => {
                // 对照 sw_spaces_before_uri：多空格容忍
                if ch == b' ' {
                    StepResult::Continue
                } else if ch == b'/' {
                    self.uri.push(ch);
                    self.after_slash = true; // 首字符即段首（对照 sw_after_slash_in_uri）
                    self.state = State::Uri;
                    StepResult::Continue
                } else {
                    // 仅 path 形式；absolute-URI（sw_schema 系列）TODO
                    StepResult::Err(ParseError::InvalidRequest)
                }
            }
            State::Uri => {
                // 标记语义对照 nginx（sw_after_slash_in_uri / sw_check_uri）：
                // - 段首 `.`（/./ 模式）→ complex；段中 `.` 仅记 uri_ext
                //   （不记 uri_ext，静态模块按需重算扩展名）
                // - 段首 `/`（// 双斜杠）→ complex
                // - `%`/`#`/`+` 任意位置 → quoted/complex/plus
                // - 控制字符（<0x20 或 0x7f）→ 400（对照 default 分支）
                match ch {
                    b' ' => {
                        self.state = State::VersionSpace;
                    }
                    b'?' => {
                        self.args = Some(Vec::new());
                        self.state = State::Args;
                    }
                    b'\r' => {
                        // HTTP/0.9：无版本串（对照 sw_http_09）
                        self.is_09 = true;
                        self.state = State::Cr;
                    }
                    b'\n' => return self.done_09(),
                    b'.' if self.after_slash => {
                        self.uri_flags.complex = true;
                        self.uri.push(ch);
                    }
                    b'.' => {
                        self.uri.push(ch);
                    }
                    b'/' if self.after_slash => {
                        self.uri_flags.complex = true; // // 模式
                        self.uri.push(ch);
                    }
                    b'/' => {
                        self.uri.push(ch);
                    }
                    b'%' => {
                        self.uri_flags.quoted = true;
                        self.uri.push(ch);
                    }
                    b'#' => {
                        self.uri_flags.complex = true;
                        self.uri.push(ch);
                    }
                    b'+' => {
                        self.uri_flags.plus = true;
                        self.uri.push(ch);
                    }
                    c if c < 0x20 || c == 0x7f => {
                        return StepResult::Err(ParseError::InvalidRequest);
                    }
                    _ => {
                        self.uri.push(ch);
                    }
                }
                self.after_slash = ch == b'/';
                StepResult::Continue
            }
            State::Args => {
                // 简化：args 段不做标记（normalize 只处理 uri 段；
                // args 中 % 等不影响 uri 归一化快路径）。TODO: 对齐
                // nginx args_start 后继续标记的全行语义（边缘场景）。
                match ch {
                    b' ' => {
                        self.state = State::VersionSpace;
                        StepResult::Continue
                    }
                    b'\r' => {
                        self.is_09 = true;
                        self.state = State::Cr;
                        StepResult::Continue
                    }
                    b'\n' => self.done_09(),
                    c if c < 0x20 || c == 0x7f => StepResult::Err(ParseError::InvalidRequest),
                    _ => {
                        self.args.get_or_insert_with(Vec::new).push(ch);
                        StepResult::Continue
                    }
                }
            }
            State::VersionSpace => {
                match ch {
                    b' ' => StepResult::Continue, // 多空格容忍
                    b'H' => {
                        self.state = State::Http(0);
                        StepResult::Continue
                    }
                    b'\r' => {
                        self.is_09 = true;
                        self.state = State::Cr;
                        StepResult::Continue
                    }
                    b'\n' => self.done_09(),
                    _ => StepResult::Err(ParseError::InvalidRequest),
                }
            }
            State::Http(progress) => {
                // 对照 sw_http_H/HT/HTT/HTTP：逐字符 "HTTP/"
                let expect = b"TTP/"[progress as usize];
                if ch != expect {
                    return StepResult::Err(ParseError::InvalidRequest);
                }
                if progress == 3 {
                    self.state = State::MajorFirst;
                } else {
                    self.state = State::Http(progress + 1);
                }
                StepResult::Continue
            }
            State::MajorFirst => {
                // 对照 sw_first_major_digit：'1'-'9'；'0' → 400
                if !(b'1'..=b'9').contains(&ch) {
                    return StepResult::Err(ParseError::InvalidRequest);
                }
                self.major = ch - b'0';
                if self.major > 1 {
                    // 对照：major > 1 → INVALID_VERSION（505）
                    return StepResult::Err(ParseError::InvalidVersion);
                }
                self.state = State::Major;
                StepResult::Continue
            }
            State::Major => {
                if ch == b'.' {
                    self.state = State::MinorFirst;
                    return StepResult::Continue;
                }
                if !ch.is_ascii_digit() {
                    return StepResult::Err(ParseError::InvalidRequest);
                }
                self.major = self.major * 10 + (ch - b'0');
                if self.major > 1 {
                    return StepResult::Err(ParseError::InvalidVersion);
                }
                StepResult::Continue
            }
            State::MinorFirst => {
                if !ch.is_ascii_digit() {
                    return StepResult::Err(ParseError::InvalidRequest);
                }
                self.minor = ch - b'0';
                self.state = State::Minor;
                StepResult::Continue
            }
            State::Minor => {
                match ch {
                    b'\r' => {
                        self.state = State::Cr;
                        StepResult::Continue
                    }
                    b'\n' => self.done_version(),
                    b' ' => {
                        self.state = State::SpacesAfterDigit;
                        StepResult::Continue
                    }
                    c if c.is_ascii_digit() => {
                        if self.minor > 99 {
                            // 对照 sw_minor_digit：>99 → INVALID_REQUEST
                            return StepResult::Err(ParseError::InvalidRequest);
                        }
                        self.minor = self.minor * 10 + (c - b'0');
                        StepResult::Continue
                    }
                    _ => StepResult::Err(ParseError::InvalidRequest),
                }
            }
            State::SpacesAfterDigit => match ch {
                b' ' => StepResult::Continue,
                b'\r' => {
                    self.state = State::Cr;
                    StepResult::Continue
                }
                b'\n' => self.done_version(),
                _ => StepResult::Err(ParseError::InvalidRequest),
            },
            State::Cr => {
                // 对照 sw_almost_done：CR 后必须 LF
                if ch == b'\n' {
                    if self.is_09 {
                        self.done_09()
                    } else {
                        self.done_version()
                    }
                } else {
                    StepResult::Err(ParseError::InvalidRequest)
                }
            }
        }
    }

    fn done_09(&self) -> StepResult {
        // HTTP/0.9 仅允许 GET（对照 research：INVALID_09_METHOD → 400）
        if self.method_enum != Some(Method::Get) {
            return StepResult::Err(ParseError::InvalidMethod);
        }
        StepResult::Done(RequestLine {
            method: Method::Get,
            uri: self.uri.clone(),
            args: self.args.clone(),
            version: HttpVersion::HTTP_0_9,
            uri_flags: self.uri_flags,
        })
    }

    fn done_version(&self) -> StepResult {
        StepResult::Done(RequestLine {
            method: self.method_enum.expect("method 已在空格处匹配"),
            uri: self.uri.clone(),
            args: self.args.clone(),
            version: HttpVersion {
                major: self.major,
                minor: self.minor,
            },
            uri_flags: self.uri_flags,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(s: &str) -> Result<RequestLine, ParseError> {
        let mut p = RequestLineParser::new();
        match p.feed(s.as_bytes()) {
            FeedResult::Complete(l) => Ok(l),
            FeedResult::Error(e) => Err(e),
            FeedResult::NeedMore => panic!("测试输入应完整解析: {:?}", s),
        }
    }

    #[test]
    fn get_basic() {
        let l = parse_line("GET /index.html HTTP/1.1\r\n").unwrap();
        assert_eq!(l.method, Method::Get);
        assert_eq!(l.uri, b"/index.html");
        assert_eq!(l.args, None);
        assert_eq!(l.version, HttpVersion::HTTP_1_1);
        assert!(!l.uri_flags.complex && !l.uri_flags.quoted && !l.uri_flags.plus);
    }

    #[test]
    fn all_16_methods() {
        for m in [
            Method::Get,
            Method::Put,
            Method::Post,
            Method::Head,
            Method::Copy,
            Method::Move,
            Method::Lock,
            Method::Mkcol,
            Method::Patch,
            Method::Trace,
            Method::Delete,
            Method::Unlock,
            Method::Options,
            Method::Connect,
            Method::Propfind,
            Method::Proppatch,
        ] {
            let line = format!("{} / HTTP/1.1\r\n", m.as_str());
            let l = parse_line(&line).unwrap();
            assert_eq!(l.method, m, "{} 应识别", m.as_str());
        }
    }

    #[test]
    fn http_10() {
        let l = parse_line("GET / HTTP/1.0\r\n").unwrap();
        assert_eq!(l.version, HttpVersion::HTTP_1_0);
    }

    #[test]
    fn http_09_no_version_crlf() {
        let l = parse_line("GET /foo\r\n").unwrap();
        assert_eq!(l.version, HttpVersion::HTTP_0_9);
        assert_eq!(l.uri, b"/foo");
    }

    #[test]
    fn http_09_lone_lf() {
        let l = parse_line("GET /foo\n").unwrap();
        assert_eq!(l.version, HttpVersion::HTTP_0_9);
    }

    #[test]
    fn http_09_non_get_rejected() {
        // 对照 INVALID_09_METHOD → 400
        assert_eq!(parse_line("POST /foo\r\n"), Err(ParseError::InvalidMethod));
    }

    #[test]
    fn with_args() {
        let l = parse_line("GET /path?a=1&b=2 HTTP/1.1\r\n").unwrap();
        assert_eq!(l.uri, b"/path");
        assert_eq!(l.args.as_deref(), Some(&b"a=1&b=2"[..]));
    }

    #[test]
    fn empty_args() {
        let l = parse_line("GET /? HTTP/1.1\r\n").unwrap();
        assert_eq!(l.args.as_deref(), Some(&b""[..]));
    }

    #[test]
    fn multiple_spaces_tolerated() {
        let l = parse_line("GET   /path   HTTP/1.1\r\n").unwrap();
        assert_eq!(l.uri, b"/path");
        // 版本号后空格（对照 sw_spaces_after_digit）
        let l2 = parse_line("GET / HTTP/1.1 \r\n").unwrap();
        assert_eq!(l2.version, HttpVersion::HTTP_1_1);
    }

    #[test]
    fn uri_flags_markers() {
        let l = parse_line("GET /a.b%20c+d#frag HTTP/1.1\r\n").unwrap();
        assert!(l.uri_flags.complex, ". 和 # → complex");
        assert!(l.uri_flags.quoted, "% → quoted");
        assert!(l.uri_flags.plus, "+ → plus");
    }

    #[test]
    fn fragmented_feed_byte_by_byte() {
        // 增量解析跨任意字节边界（io_uring 分片读语义）
        let full = b"POST /api/x?a=1 HTTP/1.1\r\n";
        let mut p = RequestLineParser::new();
        let mut result = None;
        for &b in full {
            match p.feed(&[b]) {
                FeedResult::NeedMore => continue,
                other => {
                    result = Some(other);
                    break;
                }
            }
        }
        match result.unwrap() {
            FeedResult::Complete(l) => {
                assert_eq!(l.method, Method::Post);
                assert_eq!(l.uri, b"/api/x");
                assert_eq!(l.args.as_deref(), Some(&b"a=1"[..]));
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn fragmented_feed_chunked() {
        // 任意分块（含跨行边界）
        let mut p = RequestLineParser::new();
        assert_eq!(p.feed(b"GET /path"), FeedResult::NeedMore);
        assert_eq!(p.feed(b" HTTP/1.1\r"), FeedResult::NeedMore);
        assert!(matches!(p.feed(b"\n"), FeedResult::Complete(_)));
    }

    #[test]
    fn lone_lf_after_version() {
        let l = parse_line("GET / HTTP/1.1\n").unwrap();
        assert_eq!(l.version, HttpVersion::HTTP_1_1);
    }

    #[test]
    fn minor_multi_digit() {
        let l = parse_line("GET / HTTP/1.11\r\n").unwrap();
        assert_eq!(l.version.minor, 11);
    }

    #[test]
    fn err_lowercase_method() {
        assert_eq!(
            parse_line("get / HTTP/1.1\r\n"),
            Err(ParseError::InvalidMethod)
        );
    }

    #[test]
    fn err_unknown_method() {
        assert_eq!(
            parse_line("FOO / HTTP/1.1\r\n"),
            Err(ParseError::InvalidMethod)
        );
    }

    #[test]
    fn err_short_method() {
        assert_eq!(
            parse_line("GE / HTTP/1.1\r\n"),
            Err(ParseError::InvalidMethod)
        );
    }

    #[test]
    fn err_uri_not_slash() {
        // absolute-URI 不支持 → 400（TODO sw_schema）
        assert_eq!(
            parse_line("GET http://x/ HTTP/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        );
    }

    #[test]
    fn err_http2_version_505() {
        // major > 1 → INVALID_VERSION（505）
        assert_eq!(
            parse_line("GET / HTTP/2.0\r\n"),
            Err(ParseError::InvalidVersion)
        );
        assert_eq!(
            parse_line("GET / HTTP/9.9\r\n"),
            Err(ParseError::InvalidVersion)
        );
    }

    #[test]
    fn err_major_zero_400() {
        // 对照 sw_first_major_digit：'0' → INVALID_REQUEST（400），非 505
        assert_eq!(
            parse_line("GET / HTTP/0.9\r\n"),
            Err(ParseError::InvalidRequest)
        );
    }

    #[test]
    fn minor_over_99_semantics() {
        // 对照 sw_minor_digit：检查在累加**之前**（minor>99 才拒），
        // 故 "1.100" 合法（minor=100），第四位数字触发拒绝
        let l = parse_line("GET / HTTP/1.100\r\n").unwrap();
        assert_eq!(l.version.minor, 100);
        assert_eq!(
            parse_line("GET / HTTP/1.1000\r\n"),
            Err(ParseError::InvalidRequest)
        );
    }

    #[test]
    fn err_protocol_prefix_mismatch() {
        // 对照 sw_http_H/HT/HTT/HTTP 逐字符匹配：任何不符 → INVALID_REQUEST（400）
        assert_eq!(
            parse_line("GET / HTTPX/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        ); // 'X' ≠ '/'
        assert_eq!(
            parse_line("GET / HTTS/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        ); // 第 3 字符 'S' ≠ 'T'
        assert_eq!(
            parse_line("GET / HTT/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        ); // 缺 'P'
    }

    #[test]
    fn err_cr_without_lf() {
        // 对照 sw_almost_done：CR 后非 LF → 400
        assert_eq!(
            parse_line("GET / HTTP/1.1\rX\n"),
            Err(ParseError::InvalidRequest)
        );
    }

    #[test]
    fn err_too_long_line_414() {
        // 8192 上限（对照 large_client_header_buffers.size）
        let mut line = b"GET /".to_vec();
        line.extend(std::iter::repeat_n(b'a', MAX_HEADER_LINE));
        line.extend_from_slice(b" HTTP/1.1\r\n");
        let mut p = RequestLineParser::new();
        assert_eq!(p.feed(&line), FeedResult::Error(ParseError::TooLongLine));
    }

    #[test]
    fn feed_after_done_is_defensive_error() {
        let mut p = RequestLineParser::new();
        assert!(matches!(
            p.feed(b"GET / HTTP/1.1\r\n"),
            FeedResult::Complete(_)
        ));
        assert_eq!(p.feed(b"x"), FeedResult::Error(ParseError::InvalidRequest));
    }

    #[test]
    fn leading_blank_line_tolerated() {
        // 对照 sw_start：行首 CR/LF 跳过
        let l = parse_line("\r\nGET / HTTP/1.1\r\n").unwrap();
        assert_eq!(l.method, Method::Get);
    }

    #[test]
    fn err_control_chars_and_bad_version() {
        // URI 控制字符（< 0x20 / 0x7f）→ InvalidRequest
        assert!(matches!(
            parse_line("GET /a\u{0001}b HTTP/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        ));
        assert!(matches!(
            parse_line("GET /a\u{007f} HTTP/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        ));
        // args 段控制字符 → InvalidRequest
        assert!(matches!(
            parse_line("GET /x?a\u{0001} HTTP/1.1\r\n"),
            Err(ParseError::InvalidRequest)
        ));
        // 版本段非数字 → InvalidRequest；major 多位 > 1 → InvalidVersion
        assert!(matches!(
            parse_line("GET / HTTP/1.x\r\n"),
            Err(ParseError::InvalidRequest)
        ));
        assert!(matches!(
            parse_line("GET / HTTP/10.1\r\n"),
            Err(ParseError::InvalidVersion)
        ));
    }

    #[test]
    fn http_09_with_args() {
        // 0.9 行带 args：\r → is_09 → done（对照 Args 态 CR 分支）
        let l = parse_line("GET /x?a=1\r\n").unwrap();
        assert!(l.version.is_09());
        assert_eq!(l.args.as_deref(), Some(&b"a=1"[..]));
        // 0.9 仅 LF 终止同样受理
        let l2 = parse_line("GET /y?a=2\n").unwrap();
        assert!(l2.version.is_09());
    }

    #[test]
    fn parser_default_impl() {
        // Default == new（对照 impl Default）
        let mut p = RequestLineParser::default();
        assert!(matches!(
            p.feed(b"GET / HTTP/1.1\r\n"),
            FeedResult::Complete(_)
        ));
    }
}

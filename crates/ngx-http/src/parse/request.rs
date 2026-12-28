//! 复合请求解析器：请求行 → header 管线。
//!
//! 对照 nginx `ngx_http_process_request_line` →
//! `ngx_http_process_request_headers` 的驱动流程：同一读缓冲中
//! 请求行完成后，剩余字节立即交 header 解析（经
//! [`RequestLineParser::feed_progress`] 的消费进度衔接）。
//!
//! M3 决策：
//! - invalid header 过滤（`ignore_invalid_headers on` 默认语义：
//!   静默丢弃，对照 process_request_header 前的判断）
//! - **不支持 pipelining**（Done 后的数据属下一请求；keepalive 场景
//!   客户端等响应后再发，nginx 的 pipelining 队列留后续）

use super::headers::{HeaderError, HeadersParser, ParsedHeader};
use super::request_line::{FeedResult, ParseError, RequestLine, RequestLineParser};

/// 解析完成的请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRequest {
    pub line: RequestLine,
    /// 已过滤 invalid 的 header 列表（顺序保留）
    pub headers: Vec<ParsedHeader>,
}

impl ParsedRequest {
    /// 按名取第一个 header 值（大小写不敏感；name 已小写化）。
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers
            .iter()
            .find(|h| h.name == name.as_bytes())
            .map(|h| h.value.as_slice())
    }

    /// header 是否重复出现（对照唯一性 header 校验）。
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    Line(ParseError),
    Header(HeaderError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestFeed {
    NeedMore,
    Done(ParsedRequest),
    Err(RequestError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Line,
    Headers,
    Finished,
    Failed,
}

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
    /// 空闲判定（对照 ngx_close_idle_connections 的 idle 语义：请求
    /// 周期重建后解析器复位、尚未收到任何请求行字节）。QUIT 排空时
    /// 用于识别"等待下一请求"的 keepalive 连接。
    pub fn is_idle(&self) -> bool {
        matches!(self.phase, Phase::Line)
            && self.line.is_none()
            && self.headers.is_empty()
            && self.rl.is_idle()
    }

    pub fn new() -> Self {
        RequestParser {
            rl: RequestLineParser::new(),
            hdr: HeadersParser::new(),
            line: None,
            headers: Vec::new(),
            phase: Phase::Line,
        }
    }

    /// 增量喂入（对照 nginx 请求处理驱动循环）。
    pub fn feed(&mut self, data: &[u8]) -> RequestFeed {
        self.feed_progress(data).0
    }

    /// 同 [`feed`]，但返回**已消费字节数**：`Done` 时 = 请求行 + 空行
    /// 结束位（其后字节属请求体——M4 body discard 据此区分 header
    /// 与 body；对照 nginx 单次解析调用后 `b->pos` 前移语义）。
    pub fn feed_progress(&mut self, data: &[u8]) -> (RequestFeed, usize) {
        match self.phase {
            Phase::Line => {
                let (res, consumed) = self.rl.feed_progress(data);
                match res {
                    FeedResult::NeedMore => (RequestFeed::NeedMore, consumed),
                    FeedResult::Complete(line) => {
                        // HTTP/0.9：无 header 阶段，请求行完成即请求完成
                        // （对照 nginx process_request_line 的 0.9 分支：
                        // 直接进 read handler，不解析 header）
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
                        // 同一 chunk 的剩余字节交 header 解析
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
            // 防御：Finished/Failed 后不应再喂（http 层重置 parser；
            // body 阶段由 http 层在 feed 之前拦截）
            Phase::Finished | Phase::Failed => (RequestFeed::NeedMore, data.len()),
        }
    }

    fn feed_headers(&mut self, data: &[u8]) -> (RequestFeed, usize) {
        match self.hdr.feed_progress(data) {
            (super::headers::HeadersFeed::NeedMore, consumed) => (RequestFeed::NeedMore, consumed),
            (super::headers::HeadersFeed::Progress { headers, done }, consumed) => {
                // ignore_invalid_headers on（默认）：静默丢弃 invalid 行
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
        // 请求行 + header + 空行全在一个 chunk（消费进度衔接验证）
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
        // 请求行跨 chunk；header 全在最后一 chunk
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
        // ignore_invalid_headers on：invalid 行静默丢弃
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
        // 控制字符 header → InvalidHeader
        assert_eq!(
            p.feed(b"GET / HTTP/1.1\r\nA\x01B: v\r\n"),
            RequestFeed::Err(RequestError::Header(HeaderError::InvalidHeader))
        );
    }

    #[test]
    fn feed_progress_body_offset() {
        // 请求行 + header + 空行 + body 起始在同一 chunk：
        // Done 时 consumed = 空行结束位（其后字节属 body——对照
        // nginx 单次解析调用后 b->pos 前移语义）
        let mut p = RequestParser::new();
        let full = b"GET /a HTTP/1.1\r\nHost: h\r\n\r\nbody...";
        let headers_end = b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n".len();
        let (feed, consumed) = p.feed_progress(full);
        match feed {
            RequestFeed::Done(_) => {}
            other => panic!("意外: {:?}", other),
        }
        assert_eq!(consumed, headers_end);

        // 跨 chunk：header 未完成时 consumed = 已吸收字节
        let mut p2 = RequestParser::new();
        let (feed2, c2) = p2.feed_progress(b"GET /a HT");
        assert_eq!(feed2, RequestFeed::NeedMore);
        assert_eq!(c2, b"GET /a HT".len());
    }

    #[test]
    fn http09_no_header_phase() {
        // HTTP/0.9：请求行完成即请求完成（无 header 阶段）
        let req = parse_all(b"GET /index.html\r\n");
        assert_eq!(req.line.method, Method::Get);
        assert_eq!(req.line.uri, b"/index.html");
        assert_eq!(req.line.version, HttpVersion::HTTP_0_9);
        assert!(req.headers.is_empty());

        // 0.9 非 GET → InvalidMethod（对照 done_09 的 400 语义）
        let mut p = RequestParser::new();
        assert_eq!(
            p.feed(b"POST /x\r\n"),
            RequestFeed::Err(RequestError::Line(ParseError::InvalidMethod))
        );
    }

    #[test]
    fn byte_by_byte_full_request() {
        // 逐字节喂入（极端分片）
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

    /// is_idle：新解析器空闲；收到请求行字节后非空闲（QUIT 排空
    /// idle 判定，对照 ngx_close_idle_connections）。
    #[test]
    fn parser_idle_detection() {
        let mut p = RequestParser::new();
        assert!(p.is_idle(), "新建解析器应空闲");
        p.feed(b"GET ");
        assert!(!p.is_idle(), "部分请求行应非空闲");
        let mut q = RequestParser::new();
        let _ = q.feed(b"GET /x HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(!q.is_idle(), "完成请求后（未重建）非空闲");
        // keepalive 转换重建后恢复空闲
        let r = RequestParser::new();
        assert!(r.is_idle());
    }
}

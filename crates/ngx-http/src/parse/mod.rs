//! 请求解析状态机（对照 nginx `src/http/ngx_http_parse.c`）。
//!
//! 设计：增量解析，可跨任意字节边界（io_uring 分片读）；
//! 解析状态存于 parser 结构（对照 nginx 把 state 存在 r->state）。
//!
//! 语义以 vendor/nginx-1.27.4 源码为准（2026-12-27 核对）：
//! - 错误码映射（对照 ngx_http_request.c process_request_line）：
//!   InvalidMethod/InvalidRequest → 400，InvalidVersion → 505，TooLongLine → 414

pub mod headers;
pub mod request;
pub mod request_line;
pub mod status_line;

pub use headers::{HeaderError, HeadersFeed, HeadersParser, ParsedHeader};
pub use request::{ParsedRequest, RequestError, RequestFeed, RequestParser};
pub use request_line::{
    FeedResult, HttpVersion, Method, ParseError, RequestLine, RequestLineParser, UriFlags,
    MAX_HEADER_LINE,
};
pub use status_line::{parse_status_line, ParsedStatusLine, StatusLineError};

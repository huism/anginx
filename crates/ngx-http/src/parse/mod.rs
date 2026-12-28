//! # Request parsing state machines
//!
//! Mirrors nginx `src/http/ngx_http_parse.c`.
//!
//! Design: incremental parsing across arbitrary byte boundaries
//! (io_uring chunked reads); parse state lives in the parser structs
//! (contrast: nginx stores state in `r->state`).
//!
//! Semantics follow the vendor/nginx-1.27.4 source (verified
//! 2026-12-27):
//!
//! - Error-code mapping (per ngx_http_request.c process_request_line):
//!   InvalidMethod/InvalidRequest → 400, InvalidVersion → 505,
//!   TooLongLine → 414
//!
//! Modules: [`request_line`] (request line), [`headers`] (header
//! lines), [`request`] (composite pipeline), [`status_line`]
//! (upstream responses).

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
pub use status_line::{
    parse_status_line, ParsedStatusLine, StatusLineError, StatusLineFeed, StatusLineParser,
};

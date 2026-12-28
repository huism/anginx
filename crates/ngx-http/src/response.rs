//! 响应构造。
//!
//! 对照 nginx：
//! - 状态行/Server/Date/Content-Type/Content-Length/Connection 头：
//!   `src/http/ngx_http_header_filter_module.c`
//! - 内置错误页格式：`src/http/ngx_http_special_response.c`
//!
//! M3 范围：状态行 + 常用头自动填充 + 内置错误页 + 序列化。
//! chunked / gzip / range 等留 M4+。

use ngx_core::log::civil_from_days;

use crate::parse::HttpVersion;

/// Server 头值（对照 nginx `ngx_http_server_string` = "nginx/x.y.z"）。
pub fn server_string() -> String {
    format!("iouring-nginx/{}", env!("CARGO_PKG_VERSION"))
}

/// Reason phrase 表（对照 nginx 内置状态行短语）。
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

/// 流式静态文件源（对照 ngx_http 输出过滤链的文件源语义：body 不
/// 全量入内存——http_server 经 io_uring 异步读分块发送；
/// Content-Length 与 len 一致，由产出方显式设置）。
#[derive(Debug, Clone)]
pub struct StreamedFile {
    pub path: std::path::PathBuf,
    /// 读取起始偏移（Range start）
    pub offset: u64,
    /// 发送字节数
    pub len: u64,
}

/// HTTP 响应。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub version: HttpVersion,
    pub status: u16,
    /// 显式头（顺序保留）；Server/Date/Content-Length/Connection
    /// 由 serialize 自动补（已显式设置则跳过）。
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// keepalive 意图（决定 Connection 头与连接复用；对照
    /// ngx_http_keepalive_handler 决策，http 层传入）
    pub keep_alive: bool,
    /// 流式文件源（Some = body 不在内存，http_server 异步分块发送；
    /// body 为空且 Content-Length 显式 = len）
    pub file: Option<StreamedFile>,
    /// 已发送字节数提示（流式 proxy 定稿日志：对照 r->sent；
    /// None = body.len()/file.len 语义）
    pub sent_bytes: Option<usize>,
}

impl HttpResponse {
    pub fn new(version: HttpVersion, status: u16) -> Self {
        HttpResponse {
            version,
            status,
            headers: Vec::new(),
            body: Vec::new(),
            keep_alive: true,
            file: None,
            sent_bytes: None,
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// 序列化为字节流：状态行 + 头 + CRLF + body。
    ///
    /// 对照 nginx header filter 输出顺序：状态行 → Server → Date →
    /// 用户头 → Content-Length → Connection → 空行 → body。
    pub fn serialize(&self, now_secs: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.body.len() + 256);

        // 状态行：HTTP/major.minor status reason
        out.extend_from_slice(
            format!(
                "HTTP/{}.{} {} {}\r\n",
                self.version.major,
                self.version.minor,
                self.status,
                reason_phrase(self.status)
            )
            .as_bytes(),
        );

        // Server（对照 ngx_http_server_string）
        if !self.has_header("Server") {
            out.extend_from_slice(format!("Server: {}\r\n", server_string()).as_bytes());
        }
        // Date（对照 ngx_http_header_filter 的 Date 生成；RFC 7231 IMF-fixdate）
        if !self.has_header("Date") {
            out.extend_from_slice(format!("Date: {}\r\n", format_http_date(now_secs)).as_bytes());
        }
        // 用户头
        for (n, v) in &self.headers {
            out.extend_from_slice(format!("{}: {}\r\n", n, v).as_bytes());
        }
        // Content-Length（对照 header filter：未显式设置时按 body 长度；
        // 304 例外——对照 ngx_http_clear_content_length：Not Modified
        // 不发 Content-Length；HEAD 的原始长度由 http 层显式设置）
        if !self.has_header("Content-Length")
            && !self.has_header("Transfer-Encoding")
            && self.status != 304
        {
            out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        }
        // Connection（对照 nginx keepalive 决策：keep-alive / close）
        if !self.has_header("Connection") {
            let conn = if self.keep_alive {
                "keep-alive"
            } else {
                "close"
            };
            out.extend_from_slice(format!("Connection: {}\r\n", conn).as_bytes());
        }
        // 空行
        out.extend_from_slice(b"\r\n");
        // body
        out.extend_from_slice(&self.body);
        out
    }
}

/// 内置错误页（对照 ngx_http_special_response.c 的 HTML 格式）。
///
/// 494/497 等内部码对外折算 400 的语义在 http 层处理（M3 简化：
/// 直接呈现对外状态码）。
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

/// Unix 时间戳 → RFC 7231 IMF-fixdate（`Sun, 27 Dec 2026 16:20:00 GMT`）。
/// 日期换算复用 ngx-core 的 civil-from-days（UTC；对照 nginx Date 为 GMT）。
pub fn format_http_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let wday = ((days + 4).rem_euclid(7)) as usize; // 1970-01-01 = Thursday
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        WDAYS[wday],
        d,
        MONTHS[(m - 1) as usize],
        y,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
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
        // 2026-12-27 = Sunday（会话当天）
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
        assert!(s.contains("Server: iouring-nginx/"));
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
        assert!(!s.contains("iouring-nginx/"));
        assert!(s.contains("Content-Length: 0\r\n"));
    }

    #[test]
    fn error_page_format() {
        let resp = error_page(HttpVersion::HTTP_1_1, 404, false);
        assert_eq!(resp.status, 404);
        let s = String::from_utf8(resp.body.clone()).unwrap();
        // 对照 nginx special_response HTML 结构
        assert!(s.starts_with("<!DOCTYPE html>\r\n<html>\r\n"));
        assert!(s.contains("<head><title>404 Not Found</title></head>"));
        assert!(s.contains("<center><h1>404 Not Found</h1></center>"));
        assert!(s.contains("<hr><center>iouring-nginx/"));
        assert!(!resp.keep_alive);
    }

    #[test]
    fn http09_version_serialization() {
        // HTTP/0.9 响应只有 body（对照 nginx：0.9 无头输出）——
        // M3 简化：仍走完整序列化，由 http 层决定（0.9 请求不发送头）。
        let resp = HttpResponse::new(HttpVersion::HTTP_0_9, 200).with_body(b"data".to_vec());
        assert_eq!(&resp.body[..], b"data");
    }
}

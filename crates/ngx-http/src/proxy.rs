//! 代理请求/响应头处理（对照 nginx `ngx_http_proxy_module.c` 的
//! 头部处理子集；M5.1 缓冲式转发的纯逻辑层）。
//!
//! 对照要点（vendor 源码核对）：
//! - 上游请求构造：`ngx_http_proxy_create_request`——请求行
//!   HTTP/1.1（`ngx_http_proxy_version_11`）、默认头列表
//!   `ngx_http_proxy_headers`（Host/Connection/Content-Length/TE/
//!   Keep-Alive/Expect/Upgrade）、客户端头转发过滤（headers->hash
//!   集合排除）、空值头跳过（`val_len == 0 → continue`）
//! - `$proxy_host`：`ngx_http_proxy_set_vars`——缺省端口（80）时
//!   仅 host，否则 host:port
//! - 响应隐藏头：`ngx_http_proxy_hide_headers`（Date/Server/X-Pad/
//!   X-Accel-*）+ hop-by-hop/帧头（Connection/Keep-Alive/TE/
//!   Transfer-Encoding/Upgrade/Trailer——M5.1 缓冲转发后按 CL 重新
//!   帧化，上游 TE 不透传）

use crate::parse::{Method, ParsedHeader};

/// 转发时排除的客户端请求头（对照 ngx_http_proxy_headers 键集：
/// Host/Connection/Content-Length/Transfer-Encoding 由代理层重建；
/// TE/Keep-Alive/Expect/Upgrade 空值 → 不发送）。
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

/// 响应侧隐藏/不透传头（对照 ngx_http_proxy_hide_headers +
/// hop-by-hop/帧头处理；Date/Server 由本端 serialize 重建）。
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
            // hop-by-hop / 帧头（M5.1：缓冲转发按 Content-Length 重新帧化）
            | b"connection"
            | b"keep-alive"
            | b"transfer-encoding"
            | b"te"
            | b"trailer"
            | b"upgrade"
            | b"proxy-connection"
    )
}

/// `$proxy_host` 计算（对照 ngx_http_proxy_set_vars：缺省端口 80 →
/// 仅 host；否则 host:port）。
pub fn proxy_host_header(host: &str, port: u16) -> String {
    if port == 80 {
        host.to_string()
    } else {
        format!("{}:{}", host, port)
    }
}

/// 上游请求构造（对照 ngx_http_proxy_create_request）。
///
/// - 请求行：`{METHOD} {uri}[?args] HTTP/1.1`（M5.1 恒 1.1，对照
///   ngx_http_proxy_version_11）
/// - Host：`proxy_host_header`（对照默认头列表首项 $proxy_host）
/// - 客户端头转发：排除 [EXCLUDED_REQUEST_HEADERS]（对照
///   headers->hash 过滤）；M5.1 偏差：头名小写（解析器已 lowercase，
///   对照 nginx 保留原 casing——HTTP 头大小写不敏感）
/// - Connection: close（对照默认列表；M5.1 无上游 keepalive）
/// - Content-Length：仅 body 非空时（对照空值头跳过）
/// - TE/Keep-Alive/Expect/Upgrade：不发送（对照空值跳过）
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

    // 请求行
    out.extend_from_slice(method.as_str().as_bytes());
    out.push(b' ');
    out.extend_from_slice(upstream_uri);
    if let Some(args) = args {
        if !args.is_empty() {
            out.push(b'?');
            out.extend_from_slice(args);
        }
    }
    out.extend_from_slice(b" HTTP/1.1\r\n");

    // Host（对照默认头列表首项）
    out.extend_from_slice(format!("Host: {}\r\n", proxy_host).as_bytes());

    // 转发的客户端头（排除集合）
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

    // Connection（对照默认列表次项；upstream keepalive 启用时发
    // keep-alive——对照 proxy_http_version 1.1 + 清空 Connection 头的
    // keepalive 配置形态）
    if keepalive {
        out.extend_from_slice(b"Connection: keep-alive\r\n");
    } else {
        out.extend_from_slice(b"Connection: close\r\n");
    }

    // Content-Length：仅 body 非空（对照 $proxy_internal_body_length
    // 空值跳过）
    if !body.is_empty() {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }

    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

/// 上游响应头过滤（对照 hide_headers + hop-by-hop；invalid 头丢弃
/// ——对照 ignore_invalid_headers 语义）。返回 (name, value) 对。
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

/// 上游响应 body 帧判定（对照 RFC 7230 + nginx header_only/1xx 处理；
/// HEAD 请求上游不回 body）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFraming {
    /// 无 body（HEAD / 1xx / 204 / 304）
    None,
    /// Content-Length: N
    Length(usize),
    /// chunked（解码后转发）
    Chunked,
    /// 至连接关闭（无 CL 的 1.0 / 未帧化响应）
    UntilClose,
}

/// 帧判定（method 为客户端请求方法——HEAD 决定上游不回 body）。
pub fn body_framing(method: Method, status: u16, headers: &[ParsedHeader]) -> BodyFraming {
    // 对照 RFC 7230 §3.3 + nginx header_only：HEAD/1xx/204/304 无 body
    if method == Method::Head || (100..200).contains(&status) || status == 204 || status == 304 {
        return BodyFraming::None;
    }
    // TE: chunked 优先（对照 RFC：TE 优先于 CL）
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
        // 对照 ngx_http_proxy_set_vars：缺省端口 → 仅 host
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
        // 请求行：HTTP/1.1 + args
        assert!(s.starts_with("GET /api/x?a=1 HTTP/1.1\r\n"), "{}", s);
        // Host 替换为 $proxy_host
        assert!(s.contains("Host: backend.internal\r\n"), "{}", s);
        // 转发头保留（小写 casing——M5.1 偏差）
        assert!(s.contains("user-agent: curl/8.0\r\n"), "{}", s);
        assert!(s.contains("accept: */*\r\n"), "{}", s);
        assert!(s.contains("x-custom: v\r\n"), "{}", s);
        // 排除集合不透传
        assert!(!s.contains("client.example"), "{}", s);
        assert!(!s.contains("keep-alive: timeout"), "{}", s);
        assert!(!s.contains("te: trailers"), "{}", s);
        assert!(!s.contains("expect:"), "{}", s);
        assert!(!s.contains("upgrade:"), "{}", s);
        assert!(!s.contains("content-length: 5"), "{}", s);
        assert!(!s.contains("transfer-encoding"), "{}", s);
        // Connection: close（代理层重建）
        assert!(s.contains("Connection: close\r\n"), "{}", s);
        // 空 body → 无 Content-Length；头块以空行结束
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
            hdr(b"bad header", b"v"), // invalid（名字含空格——解析器会标 invalid）
        ];
        let mut headers = headers;
        // 手工标 invalid 模拟解析器产物
        headers.last_mut().unwrap().invalid = true;

        let filtered = filter_response_headers(&headers);
        let names: Vec<&str> = filtered.iter().map(|(n, _)| n.as_str()).collect();
        // 保留
        assert!(names.contains(&"content-type"));
        assert!(names.contains(&"cache-control"));
        assert!(names.contains(&"etag"));
        // 隐藏（Date/Server 本端重建；X-Accel-*/X-Pad 隐藏）
        assert!(!names.contains(&"date"));
        assert!(!names.contains(&"server"));
        assert!(!names.contains(&"x-accel-redirect"));
        assert!(!names.contains(&"x-pad"));
        // hop-by-hop/帧头不透传
        assert!(!names.contains(&"connection"));
        assert!(!names.contains(&"transfer-encoding"));
        assert!(!names.contains(&"keep-alive"));
        // invalid 丢弃；保留集 = content-type/cache-control/etag
        assert_eq!(filtered.len(), 3);
    }

    #[test]
    fn body_framing_decisions() {
        // HEAD → 无 body
        assert_eq!(body_framing(Method::Head, 200, &[]), BodyFraming::None);
        // 1xx/204/304 → 无 body
        assert_eq!(body_framing(Method::Get, 100, &[]), BodyFraming::None);
        assert_eq!(body_framing(Method::Get, 204, &[]), BodyFraming::None);
        assert_eq!(body_framing(Method::Get, 304, &[]), BodyFraming::None);
        // CL
        let h = vec![hdr(b"content-length", b"42")];
        assert_eq!(body_framing(Method::Get, 200, &h), BodyFraming::Length(42));
        // chunked 优先于 CL（对照 RFC）
        let h2 = vec![
            hdr(b"transfer-encoding", b"chunked"),
            hdr(b"content-length", b"42"),
        ];
        assert_eq!(body_framing(Method::Get, 200, &h2), BodyFraming::Chunked);
        // 无帧化 → UntilClose
        assert_eq!(body_framing(Method::Get, 200, &[]), BodyFraming::UntilClose);
    }
}

//! access log 行格式（对照 nginx `ngx_http_log_module` +
//! `ngx_http_log_request.c`）。
//!
//! # M4 简化决策
//!
//! - 仅内置 `combined` 格式（自定义 `log_format` 指令留后续）
//! - `$time_local` 用 UTC + `+0000`（nginx 为本地时间+偏移；
//!   时区换算留后续）
//! - `$remote_user` 恒 `-`（无 auth 模块）
//! - `$request` 由解析结果重组（对照原始请求行；0.9 无版本段）

use ngx_core::log::civil_from_days;

/// 日志格式（M4：仅 combined）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccessLogFormat {
    /// `$remote_addr - $remote_user [$time_local] "$request"
    ///  $status $body_bytes_sent "$http_referer" "$http_user_agent"`
    /// （对照 nginx 缺省 combined 格式）
    #[default]
    Combined,
}

/// 单条日志所需字段（http 层在响应构造时收集）。
pub struct LogFields<'a> {
    /// `$remote_addr`
    pub remote_addr: &'a str,
    /// `$time_local`（Unix 秒）
    pub time_secs: u64,
    /// `$request`（重组的请求行）
    pub request: &'a str,
    /// `$status`
    pub status: u16,
    /// `$body_bytes_sent`（HEAD 为 0：body 未发送）
    pub body_bytes_sent: usize,
    /// `$http_referer`（None → "-"）
    pub referer: Option<&'a str>,
    /// `$http_user_agent`（None → "-"）
    pub user_agent: Option<&'a str>,
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `$time_local`：`27/Dec/2026:17:59:01 +0000`（对照 nginx
/// `ngx_http_log_script` 的 time_local 脚本；M4 UTC）。
pub fn format_time_local(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:02}/{}.{:04}:{:02}:{:02}:{:02} +0000",
        d,
        MONTHS[(m - 1) as usize],
        y,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// combined 格式一行（不含换行符；对照 ngx_http_log_request 输出顺序）。
pub fn format_combined(f: &LogFields) -> String {
    format!(
        "{} - - [{}] \"{}\" {} {} \"{}\" \"{}\"",
        f.remote_addr,
        format_time_local(f.time_secs),
        f.request,
        f.status,
        f.body_bytes_sent,
        f.referer.unwrap_or("-"),
        f.user_agent.unwrap_or("-"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_local_epoch() {
        assert_eq!(format_time_local(0), "01/Jan.1970:00:00:00 +0000");
    }

    #[test]
    fn time_local_known() {
        // 1_798_329_600 = 2026-12-27 00:00:00 UTC（Sunday，会话当天）；
        // +58800s = 16:20:00
        assert_eq!(
            format_time_local(1_798_329_600),
            "27/Dec.2026:00:00:00 +0000"
        );
        assert_eq!(
            format_time_local(1_798_329_600 + 58_800),
            "27/Dec.2026:16:20:00 +0000"
        );
    }

    #[test]
    fn combined_line_layout() {
        let f = LogFields {
            remote_addr: "127.0.0.1",
            time_secs: 1_798_329_600 + 58_800,
            request: "GET /index.html HTTP/1.1",
            status: 200,
            body_bytes_sent: 13,
            referer: Some("http://example.com"),
            user_agent: Some("curl/8.0"),
        };
        assert_eq!(
            format_combined(&f),
            r#"127.0.0.1 - - [27/Dec.2026:16:20:00 +0000] "GET /index.html HTTP/1.1" 200 13 "http://example.com" "curl/8.0""#
        );
    }

    #[test]
    fn combined_missing_headers_dash() {
        let f = LogFields {
            remote_addr: "::1",
            time_secs: 0,
            request: "GET / HTTP/0.9",
            status: 404,
            body_bytes_sent: 0,
            referer: None,
            user_agent: None,
        };
        let line = format_combined(&f);
        // 缺失 referer/UA → 行尾两个 "-"
        assert!(line.ends_with("\"-\" \"-\""), "缺失头 → -");
        assert!(line.starts_with("::1 - - "));
        assert!(line.contains(" 404 0 "));
    }
}

//! # Access log line formatting
//!
//! Mirrors nginx `ngx_http_log_module` + `ngx_http_log_request.c`.
//!
//! # Simplification decisions
//!
//! - `log_format` supports a **known-variable subset** (log
//!   variables are resolved by the log module itself):
//!   `$remote_addr`,
//!   `$remote_user`, `$time_local`, `$time_iso8601`, `$request`,
//!   `$request_method`, `$request_uri`, `$status`,
//!   `$body_bytes_sent`, `$http_referer`, `$http_user_agent`;
//!   unknown variables → config error
//! - `escape=default|json|none`: default/none render our variables
//!   raw (nginx's default escaping is type-aware — deviation);
//!   json escapes special characters only (mirrors ngx_escape_json —
//!   no added quotes; the user's format string places them)
//! - `$time_local`/`$time_iso8601` use UTC + `+0000`/`+00:00`
//!   (nginx uses local time — timezone conversion left for later)
//! - `$remote_user` is always `-` (no auth module)
//! - `$request` is rebuilt from the parse result (vs. the original
//!   request line; HTTP/0.9 has no version segment)
//!
//! ```
//! use ngx_http::access_log::{format_combined, LogFields};
//!
//! let line = format_combined(&LogFields {
//!     remote_addr: "127.0.0.1",
//!     time_secs: 1_798_329_600,
//!     request: "GET / HTTP/1.1",
//!     method: "GET",
//!     uri: "/",
//!     status: 200,
//!     body_bytes_sent: 11,
//!     referer: None,
//!     user_agent: Some("curl/8"),
//! });
//! assert!(line.starts_with("127.0.0.1 - - [27/Dec/2026:00:00:00 +0000]"));
//! assert!(line.contains("\"GET / HTTP/1.1\" 200 11"));
//! ```

use ngx_core::log::civil_from_days;

/// Log format (combined only — legacy slot; custom `log_format`
/// definitions live in [`LogFormat`] resolved by name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccessLogFormat {
    /// `$remote_addr - $remote_user [$time_local] "$request"
    ///  $status $body_bytes_sent "$http_referer" "$http_user_agent"`
    /// (mirrors the nginx default combined format)
    #[default]
    Combined,
}

/// A known log variable (subset of the ngx_http_log_module variable
/// table — the log module resolves its own variable subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogVar {
    RemoteAddr,
    RemoteUser,
    TimeLocal,
    TimeIso8601,
    Request,
    RequestMethod,
    RequestUri,
    Status,
    BodyBytesSent,
    HttpReferer,
    HttpUserAgent,
}

impl LogVar {
    /// `$name` → variable (unknown → None — config error at parse).
    pub fn from_name(name: &str) -> Option<LogVar> {
        Some(match name {
            "remote_addr" => LogVar::RemoteAddr,
            "remote_user" => LogVar::RemoteUser,
            "time_local" => LogVar::TimeLocal,
            "time_iso8601" => LogVar::TimeIso8601,
            "request" => LogVar::Request,
            "request_method" => LogVar::RequestMethod,
            "request_uri" => LogVar::RequestUri,
            "status" => LogVar::Status,
            "body_bytes_sent" => LogVar::BodyBytesSent,
            "http_referer" => LogVar::HttpReferer,
            "http_user_agent" => LogVar::HttpUserAgent,
            _ => return None,
        })
    }
}

/// Value-escaping mode (mirrors the `escape=` parameter of
/// log_format; deviations recorded in the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogEscape {
    /// `escape=default` — our variables render raw (nginx's default
    /// escaping is type-aware — deviation)
    #[default]
    Default,
    /// `escape=none` — raw
    None,
    /// `escape=json` — variable values JSON-escaped (no added
    /// quotes — mirrors ngx_escape_json usage in the log module)
    Json,
}

/// One compiled log format token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogToken {
    /// Literal text
    Lit(String),
    /// Variable reference
    Var(LogVar),
}

/// A compiled `log_format` definition (tokens + escape mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFormat {
    pub tokens: Vec<LogToken>,
    pub escape: LogEscape,
}

/// Parse `log_format` directive arguments (after the format name):
/// optional `escape=` parameter, then the format strings — multiple
/// string arguments concatenate directly (mirrors
/// ngx_http_log_module's value concatenation). Unknown `$variable`
/// → `ConfigError::LogFormatInvalid`.
///
/// ```
/// use ngx_http::access_log::parse_log_format;
///
/// let f = parse_log_format(&["escape=json".to_string(),
///                            "$remote_addr \"$request\"".to_string()])
///     .unwrap();
/// assert_eq!(f.escape, ngx_http::access_log::LogEscape::Json);
/// assert_eq!(f.tokens.len(), 4); // var / lit / var / lit
/// ```
pub fn parse_log_format(args: &[String]) -> Result<LogFormat, crate::config::ConfigError> {
    let mut escape = LogEscape::default();
    let mut strings: Vec<&str> = Vec::new();
    for a in args {
        if let Some(v) = a.strip_prefix("escape=") {
            escape = match v {
                "default" => LogEscape::Default,
                "json" => LogEscape::Json,
                "none" => LogEscape::None,
                other => {
                    return Err(crate::config::ConfigError::LogFormatInvalid(format!(
                        "invalid escape value \"{}\"",
                        other
                    )))
                }
            };
        } else {
            strings.push(a);
        }
    }
    // multiple strings joined directly (cf. ngx_http_log_module value concatenation)
    let mut joined = String::new();
    for s in &strings {
        joined.push_str(s); // direct append (cf. ngx_http_log_module separator-less join)
    }
    let mut tokens = Vec::new();
    let mut lit = String::new();
    let bytes: Vec<char> = joined.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '$' {
            // variable name: letters, digits, underscore (cf. ngx_http_log variable scan)
            let mut name = String::new();
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_alphanumeric() || bytes[j] == '_') {
                name.push(bytes[j]);
                j += 1;
            }
            match LogVar::from_name(&name) {
                Some(v) => {
                    if !lit.is_empty() {
                        tokens.push(LogToken::Lit(std::mem::take(&mut lit)));
                    }
                    tokens.push(LogToken::Var(v));
                }
                None => {
                    return Err(crate::config::ConfigError::LogFormatInvalid(format!(
                        "unknown \"${}\" variable in log format",
                        name
                    )))
                }
            }
            i = j;
        } else {
            lit.push(bytes[i]);
            i += 1;
        }
    }
    if !lit.is_empty() {
        tokens.push(LogToken::Lit(lit));
    }
    Ok(LogFormat { tokens, escape })
}

/// Fields needed for one log line (collected by the http layer while
/// building the response).
pub struct LogFields<'a> {
    /// `$remote_addr`.
    pub remote_addr: &'a str,
    /// `$time_local` (Unix seconds).
    pub time_secs: u64,
    /// `$request` (the rebuilt request line).
    pub request: &'a str,
    /// `$request_method`.
    pub method: &'a str,
    /// `$request_uri` (uri + query when present — the parse result
    /// keeps them separate; concatenation mirrors nginx's
    /// `$request_uri`).
    pub uri: &'a str,
    /// `$status`.
    pub status: u16,
    /// `$body_bytes_sent` (0 for HEAD: no body sent).
    pub body_bytes_sent: usize,
    /// `$http_referer` (`None` → "-").
    pub referer: Option<&'a str>,
    /// `$http_user_agent` (`None` → "-").
    pub user_agent: Option<&'a str>,
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `$time_local`: `27/Dec/2026:17:59:01 +0000` (mirrors the
/// time_local script of nginx `ngx_http_log_script`; uses UTC).
///
/// ```
/// use ngx_http::access_log::format_time_local;
///
/// assert_eq!(format_time_local(0), "01/Jan/1970:00:00:00 +0000");
/// ```
pub fn format_time_local(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:02}/{}/{:04}:{:02}:{:02}:{:02} +0000",
        d,
        MONTHS[(m - 1) as usize],
        y,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// `$time_iso8601`: `2026-12-27T16:20:00+00:00` (mirrors the
/// iso8601 script of nginx `ngx_http_log_script`; UTC — deviation
/// recorded in the module docs).
///
/// ```
/// use ngx_http::access_log::format_time_iso8601;
///
/// assert_eq!(format_time_iso8601(0), "1970-01-01T00:00:00+00:00");
/// ```
pub fn format_time_iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        y,
        m,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// One combined-format line (without trailing newline; output order
/// per ngx_http_log_request).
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

/// Render one line from a compiled [`LogFormat`] (mirrors
/// ngx_http_log_script's per-token evaluation; escape mode applies
/// to variable values only).
pub fn format_custom(f: &LogFormat, lf: &LogFields) -> String {
    let mut out = String::new();
    for t in &f.tokens {
        match t {
            LogToken::Lit(s) => out.push_str(s),
            LogToken::Var(v) => {
                let raw = var_value(*v, lf);
                match f.escape {
                    // json: escapes only characters that need escaping (cf. ngx_escape_json —
                    // no surrounding quotes; the user format string supplies its own)
                    LogEscape::Json => json_escape_into(&mut out, &raw),
                    LogEscape::Default | LogEscape::None => out.push_str(&raw),
                }
            }
        }
    }
    out
}

/// Variable value resolution (missing headers → "-"; mirrors
/// ngx_http_log's empty-value convention).
fn var_value(v: LogVar, f: &LogFields) -> String {
    match v {
        LogVar::RemoteAddr => f.remote_addr.to_string(),
        LogVar::RemoteUser => "-".to_string(),
        LogVar::TimeLocal => format_time_local(f.time_secs),
        LogVar::TimeIso8601 => format_time_iso8601(f.time_secs),
        LogVar::Request => f.request.to_string(),
        LogVar::RequestMethod => f.method.to_string(),
        LogVar::RequestUri => f.uri.to_string(),
        LogVar::Status => f.status.to_string(),
        LogVar::BodyBytesSent => f.body_bytes_sent.to_string(),
        LogVar::HttpReferer => f.referer.unwrap_or("-").to_string(),
        LogVar::HttpUserAgent => f.user_agent.unwrap_or("-").to_string(),
    }
}

/// JSON string escaping (subset of the escape=json variable-value
/// escaping: `"`/`\`/control characters; nginx's full escape table is
/// left for later).
fn json_escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_local_epoch() {
        assert_eq!(format_time_local(0), "01/Jan/1970:00:00:00 +0000");
    }

    #[test]
    fn time_local_known() {
        // 1_798_329_600 = 2026-12-27 00:00:00 UTC (Sunday);
        // +58800s = 16:20:00
        assert_eq!(
            format_time_local(1_798_329_600),
            "27/Dec/2026:00:00:00 +0000"
        );
        assert_eq!(
            format_time_local(1_798_329_600 + 58_800),
            "27/Dec/2026:16:20:00 +0000"
        );
    }

    #[test]
    fn iso8601_format() {
        assert_eq!(format_time_iso8601(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(
            format_time_iso8601(1_798_329_600 + 58_800),
            "2026-12-27T16:20:00+00:00"
        );
    }

    #[test]
    fn combined_line_layout() {
        let f = LogFields {
            remote_addr: "127.0.0.1",
            time_secs: 1_798_329_600 + 58_800,
            request: "GET /index.html HTTP/1.1",
            method: "GET",
            uri: "/index.html",
            status: 200,
            body_bytes_sent: 13,
            referer: Some("http://example.com"),
            user_agent: Some("curl/8.0"),
        };
        assert_eq!(
            format_combined(&f),
            r#"127.0.0.1 - - [27/Dec/2026:16:20:00 +0000] "GET /index.html HTTP/1.1" 200 13 "http://example.com" "curl/8.0""#
        );
    }

    #[test]
    fn combined_missing_headers_dash() {
        let f = LogFields {
            remote_addr: "::1",
            time_secs: 0,
            request: "GET / HTTP/0.9",
            method: "GET",
            uri: "/",
            status: 404,
            body_bytes_sent: 0,
            referer: None,
            user_agent: None,
        };
        let line = format_combined(&f);
        // missing referer/UA → two "-" at line end
        assert!(line.ends_with("\"-\" \"-\""), "缺失头 → -");
        assert!(line.starts_with("::1 - - "));
        assert!(line.contains(" 404 0 "));
    }

    /// log_format compilation + custom line rendering (cf. the token
    /// evaluation of ngx_http_log_script; escape=json escapes variable
    /// values and adds quotes).
    #[test]
    fn custom_format_rendering() {
        let f = LogFields {
            remote_addr: "10.0.0.1",
            time_secs: 1_798_329_600,
            request: "GET /a?b=1 HTTP/1.1",
            method: "GET",
            uri: "/a",
            status: 404,
            body_bytes_sent: 7,
            referer: None,
            user_agent: Some("ua \"x\""),
        };

        // default (no escape): raw value
        let fmt = parse_log_format(&[
            "$remote_addr $time_local \"$request_method $request_uri\" $status $body_bytes_sent \"$http_user_agent\" $http_referer".to_string(),
        ])
        .unwrap();
        let line = format_custom(&fmt, &f);
        // default (no escape): raw variable output (quotes inside UA unescaped)
        assert_eq!(
            line,
            r#"10.0.0.1 27/Dec/2026:00:00:00 +0000 "GET /a" 404 7 "ua "x"" -"#
        );

        // escape=json: variable value JSON-escaped + quoted
        let fmtj = parse_log_format(&[
            "escape=json".to_string(),
            "$http_user_agent $status".to_string(),
        ])
        .unwrap();
        let line = format_custom(&fmtj, &f);
        // json escape (unquoted — cf. ngx_escape_json): quotes inside UA escaped
        assert_eq!(line, r#"ua \"x\" 404"#);

        // iso8601 variable
        let fmti = parse_log_format(&["$time_iso8601".to_string()]).unwrap();
        assert_eq!(format_custom(&fmti, &f), "2026-12-27T00:00:00+00:00");

        // multiple strings joined directly (cf. ngx_http_log_module separator-less join)
        let fmt2 = parse_log_format(&["$status".to_string(), " $remote_addr".to_string()]).unwrap();
        assert_eq!(format_custom(&fmt2, &f), "404 10.0.0.1");
    }

    /// Unknown variable / invalid escape → config-time error.
    #[test]
    fn custom_format_errors() {
        let e = parse_log_format(&["$no_such_var".to_string()]).unwrap_err();
        assert!(
            matches!(e, crate::config::ConfigError::LogFormatInvalid(_)),
            "{:?}",
            e
        );
        let e = parse_log_format(&["escape=yes".to_string(), "$status".to_string()]).unwrap_err();
        assert!(
            matches!(e, crate::config::ConfigError::LogFormatInvalid(_)),
            "{:?}",
            e
        );
    }
}

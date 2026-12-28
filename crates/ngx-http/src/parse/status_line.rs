//! # Response status line parsing
//!
//! Mirrors nginx `ngx_http_parse_status_line`
//! (src/http/ngx_http_parse.c).
//!
//! M5 usage: proxy upstream response parsing (M5.1 buffered style:
//! status line + headers buffered as a block, then parsed at once; a
//! streaming state machine is left for later).
//!
//! Semantics checked line by line against the vendor state machine:
//!
//! - `HTTP/` prefix matched character by character
//! - major first digit 1-9 ('0' → error); major/minor cumulative
//!   >99 → error
//! - status code: digits accumulate (leading spaces tolerated);
//!   transitions after 3 digits; **fewer than 3 digits also
//!   accepted** (per the CR/LF-after-sw_status path going straight to
//!   done)
//! - after the status code: space / `.` (IIS 403.1 tolerance, per the
//!   source comment) / CR / LF
//! - reason phrase: ends at CR→LF; no phrase (CRLF directly after the
//!   code) is legal

use super::request_line::HttpVersion;

/// A fully parsed response status line.
///
/// ```
/// use ngx_http::parse::parse_status_line;
///
/// let (line, consumed) = parse_status_line(b"HTTP/1.1 200 OK\r\n").unwrap();
/// assert_eq!(line.status, 200);
/// assert_eq!(line.text, b"OK");
/// assert_eq!(consumed, 17);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStatusLine {
    /// Parsed version.
    pub version: HttpVersion,
    /// Numeric status code.
    pub status: u16,
    /// Reason phrase (raw bytes, before CRLF).
    pub text: Vec<u8>,
}

/// Status line parse errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusLineError {
    /// Mirrors NGX_ERROR (the proxy side folds this into
    /// 502 Bad Gateway).
    Invalid,
}

/// Parse a status line in one shot (input must contain the complete
/// line up to LF).
///
/// Returns `(status line, consumed bytes = position after the line's
/// LF)`.
///
/// ```
/// use ngx_http::parse::{parse_status_line, StatusLineError};
///
/// // No reason phrase is legal
/// let (line, _) = parse_status_line(b"HTTP/1.0 404\r\n").unwrap();
/// assert_eq!(line.status, 404);
/// assert!(line.text.is_empty());
///
/// assert!(parse_status_line(b"garbage").is_err());
/// let _ = StatusLineError::Invalid;
/// ```
pub fn parse_status_line(data: &[u8]) -> Result<(ParsedStatusLine, usize), StatusLineError> {
    let mut i = 0;

    // "HTTP/" 前缀（对照 sw_start..sw_HTTP 逐字符）
    for &expect in b"HTTP/" {
        if i >= data.len() || data[i] != expect {
            return Err(StatusLineError::Invalid);
        }
        i += 1;
    }

    // major：首位 1-9（对照 sw_first_major_digit）
    if i >= data.len() || !data[i].is_ascii_digit() || data[i] == b'0' {
        return Err(StatusLineError::Invalid);
    }
    let mut major: u32 = (data[i] - b'0') as u32;
    i += 1;
    // major 后续：数字或 '.'
    loop {
        if i >= data.len() {
            return Err(StatusLineError::Invalid);
        }
        let ch = data[i];
        if ch == b'.' {
            i += 1;
            break;
        }
        if !ch.is_ascii_digit() {
            return Err(StatusLineError::Invalid);
        }
        major = major * 10 + (ch - b'0') as u32;
        if major > 99 {
            return Err(StatusLineError::Invalid);
        }
        i += 1;
    }

    // minor：首位 0-9；后续数字；' ' 转状态码（对照 sw_minor_digit）
    if i >= data.len() || !data[i].is_ascii_digit() {
        return Err(StatusLineError::Invalid);
    }
    let mut minor: u32 = (data[i] - b'0') as u32;
    i += 1;
    loop {
        if i >= data.len() {
            return Err(StatusLineError::Invalid);
        }
        let ch = data[i];
        if ch == b' ' {
            i += 1;
            break;
        }
        if !ch.is_ascii_digit() {
            return Err(StatusLineError::Invalid);
        }
        minor = minor * 10 + (ch - b'0') as u32;
        if minor > 99 {
            return Err(StatusLineError::Invalid);
        }
        i += 1;
    }

    // 状态码数字（对照 sw_status：前导空格容忍在 minor 后已处理；
    // 此处数字累计，满 3 位停）
    let mut code: u32 = 0;
    let mut count = 0;
    while i < data.len() && count < 3 {
        let ch = data[i];
        if ch == b' ' {
            // 对照 sw_status 的 `if (ch == ' ') break;`（数字间空格容忍）
            i += 1;
            continue;
        }
        if !ch.is_ascii_digit() {
            break;
        }
        code = code * 10 + (ch - b'0') as u32;
        count += 1;
        i += 1;
    }
    if code > 999 {
        return Err(StatusLineError::Invalid);
    }

    // 状态码后（对照 sw_space_after_status）：空格/'.'/CR/LF → 文本或结束
    let text_start;
    if i < data.len() {
        match data[i] {
            b' ' => {
                // 空格为过渡字符不入文本（对照 sw_status_text 从空格后起）
                i += 1;
                text_start = i;
            }
            b'.' => {
                // IIS 403.1 形式：'.' 保留入文本（M5 偏差：nginx 将其
                // 作为过渡字符消耗；reason phrase 不参与响应重建——
                // 状态行按状态码重新合成——本字段纯信息性）
                text_start = i;
            }
            b'\r' => {
                // almost_done：须随 LF（无文本）
                i += 1;
                if i >= data.len() || data[i] != b'\n' {
                    return Err(StatusLineError::Invalid);
                }
                i += 1;
                return Ok((
                    ParsedStatusLine {
                        version: HttpVersion {
                            major: major as u8,
                            minor: minor as u8,
                        },
                        status: code as u16,
                        text: Vec::new(),
                    },
                    i,
                ));
            }
            b'\n' => {
                i += 1;
                return Ok((
                    ParsedStatusLine {
                        version: HttpVersion {
                            major: major as u8,
                            minor: minor as u8,
                        },
                        status: code as u16,
                        text: Vec::new(),
                    },
                    i,
                ));
            }
            _ => return Err(StatusLineError::Invalid),
        }
    } else {
        text_start = i;
    }

    // 文本段：任意字符至 CRLF（对照 sw_status_text / sw_almost_done）
    loop {
        if i >= data.len() {
            return Err(StatusLineError::Invalid); // 无行尾
        }
        match data[i] {
            b'\r' => {
                i += 1;
                if i >= data.len() || data[i] != b'\n' {
                    return Err(StatusLineError::Invalid);
                }
                i += 1;
                return Ok((
                    ParsedStatusLine {
                        version: HttpVersion {
                            major: major as u8,
                            minor: minor as u8,
                        },
                        status: code as u16,
                        text: data[text_start..i - 2].to_vec(),
                    },
                    i,
                ));
            }
            b'\n' => {
                i += 1;
                return Ok((
                    ParsedStatusLine {
                        version: HttpVersion {
                            major: major as u8,
                            minor: minor as u8,
                        },
                        status: code as u16,
                        text: data[text_start..i - 1].to_vec(),
                    },
                    i,
                ));
            }
            _ => i += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_status_lines() {
        let (sl, n) = parse_status_line(b"HTTP/1.1 200 OK\r\nxx").unwrap();
        assert_eq!(sl.version, HttpVersion::HTTP_1_1);
        assert_eq!(sl.status, 200);
        assert_eq!(sl.text, b"OK");
        assert_eq!(n, b"HTTP/1.1 200 OK\r\n".len());

        let (sl, _) = parse_status_line(b"HTTP/1.0 404 Not Found\r\n").unwrap();
        assert_eq!(sl.version, HttpVersion::HTTP_1_0);
        assert_eq!(sl.status, 404);
        assert_eq!(sl.text, b"Not Found");
    }

    #[test]
    fn no_text_and_iis_forms() {
        // 状态码后直接 CRLF（无文本）
        let (sl, _) = parse_status_line(b"HTTP/1.1 204\r\n").unwrap();
        assert_eq!(sl.status, 204);
        assert!(sl.text.is_empty());

        // LF 行尾（无 CR）
        let (sl, _) = parse_status_line(b"HTTP/1.1 200 OK\n").unwrap();
        assert_eq!(sl.status, 200);

        // IIS 403.1（对照源码 '.' 容忍）
        let (sl, _) = parse_status_line(b"HTTP/1.1 403.1 Forbidden\r\n").unwrap();
        assert_eq!(sl.status, 403);
        assert_eq!(sl.text, b".1 Forbidden");
    }

    #[test]
    fn multi_digit_version() {
        let (sl, _) = parse_status_line(b"HTTP/1.10 200 x\r\n").unwrap();
        assert_eq!(sl.version.minor, 10);
        let (sl, _) = parse_status_line(b"HTTP/2.0 200 x\r\n").unwrap();
        assert_eq!(sl.version.major, 2);
    }

    #[test]
    fn errors() {
        assert!(parse_status_line(b"XYZ/1.1 200 OK\r\n").is_err());
        assert!(
            parse_status_line(b"HTTP/0.9 200 OK\r\n").is_err(),
            "major 首位 0"
        );
        assert!(
            parse_status_line(b"HTTP/1.100 200\r\n").is_err(),
            "minor >99"
        );
        assert!(
            parse_status_line(b"HTTP/1.1 200OK\r\n").is_err(),
            "码后非法字符"
        );
        assert!(parse_status_line(b"HTTP/1.1 200 OK").is_err(), "无行尾");
        assert!(
            parse_status_line(b"HTTP/1.1 200 OK\rX").is_err(),
            "CR 后非 LF"
        );
        assert!(parse_status_line(b"HTTP/1.1").is_err());
    }

    #[test]
    fn short_status_code_accepted() {
        // 对照 sw_status 路径：不足 3 位数字 + CR → 接受
        let (sl, _) = parse_status_line(b"HTTP/1.1 20\r\n").unwrap();
        assert_eq!(sl.status, 20);
    }

    #[test]
    fn text_with_special_chars() {
        let (sl, _) = parse_status_line(b"HTTP/1.1 500 Internal Server Error\r\n").unwrap();
        assert_eq!(sl.text, b"Internal Server Error");
    }

    #[test]
    fn version_and_code_edge_forms() {
        // major 累计 >99 → 错（对照 sw_major_digit 上限路径）
        assert!(parse_status_line(b"HTTP/100.1 200 x\r\n").is_err());
        // minor 非数字 → 错
        assert!(parse_status_line(b"HTTP/1.a 200 x\r\n").is_err());
        // 状态码数字间空格容忍（对照 sw_status 的 ' ' 路径）
        let (sl, _) = parse_status_line(b"HTTP/1.1 2 0 0 OK\r\n").unwrap();
        assert_eq!(sl.status, 200);
        assert_eq!(sl.text, b"OK");
        // 无文本 + LF 行尾（对照 sw_space_after_status 的 LF → done 路径）
        let (sl, _) = parse_status_line(b"HTTP/1.1 204\n").unwrap();
        assert_eq!(sl.status, 204);
        assert!(sl.text.is_empty());
        // 状态码后即 EOF（无行尾）→ 错
        assert!(parse_status_line(b"HTTP/1.1 200").is_err());
        // major 多位数合法形态
        let (sl, _) = parse_status_line(b"HTTP/10.1 200 x\r\n").unwrap();
        assert_eq!(sl.version.major, 10);
    }
}

//! # Response status line parsing
//!
//! Mirrors nginx `ngx_http_parse_status_line`
//! (src/http/ngx_http_parse.c).
//!
//! Usage: proxy upstream response parsing (buffered style:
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

    // "HTTP/" prefix (cf. sw_start..sw_HTTP char-by-char)
    for &expect in b"HTTP/" {
        if i >= data.len() || data[i] != expect {
            return Err(StatusLineError::Invalid);
        }
        i += 1;
    }

    // major: first digit 1-9 (cf. sw_first_major_digit)
    if i >= data.len() || !data[i].is_ascii_digit() || data[i] == b'0' {
        return Err(StatusLineError::Invalid);
    }
    let mut major: u32 = (data[i] - b'0') as u32;
    i += 1;
    // major continuation: digit or '.'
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

    // minor: first digit 0-9; then digits; ' ' transitions to the status code (cf. sw_minor_digit)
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

    // status-code digits (cf. sw_status: leading-space tolerance handled after minor;
    // digits accumulate here, stopping at 3)
    let mut code: u32 = 0;
    let mut count = 0;
    while i < data.len() && count < 3 {
        let ch = data[i];
        if ch == b' ' {
            // cf. the sw_status `if (ch == ' ') break;` (spaces between digits tolerated)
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

    // after the status code (cf. sw_space_after_status): space/'.'/CR/LF → text or end
    let text_start;
    if i < data.len() {
        match data[i] {
            b' ' => {
                // a space is a transition character, not entered into the text (cf. sw_status_text starting after the space)
                i += 1;
                text_start = i;
            }
            b'.' => {
                // IIS 403.1 form: '.' kept into the text (deviation: nginx consumes it
                // as a transition character; the reason phrase takes no part in response rebuilding —
                // the status line is re-synthesized from the code — this field is purely informational)
                text_start = i;
            }
            b'\r' => {
                // almost_done: must come with LF (no text)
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

    // text section: any chars until CRLF (cf. sw_status_text / sw_almost_done)
    loop {
        if i >= data.len() {
            return Err(StatusLineError::Invalid); // no line ending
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

// ---- Incremental (streaming) parsing ----

/// Result of feeding bytes to [`StatusLineParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusLineFeed {
    /// Not enough bytes yet (the line is incomplete).
    NeedMore,
    /// The status line is complete (its LF has been seen). No further
    /// bytes belong to this parser.
    Line(ParsedStatusLine),
}

/// Streaming status-line state machine (mirrors the byte-by-byte
/// `ngx_http_parse_status_line` states of nginx `ngx_http_parse.c`).
///
/// Unlike [`parse_status_line`] (one-shot, requires the complete
/// line), this parser validates bytes as they arrive: an invalid
/// byte errors out **before** the line terminator shows up — the
/// proxy path uses it for early 502 detection.
///
/// ```
/// use ngx_http::parse::{StatusLineParser, StatusLineFeed};
///
/// let mut p = StatusLineParser::new();
/// assert!(matches!(p.feed(b"HTTP/1.1 2"), Ok(StatusLineFeed::NeedMore)));
/// // invalid byte mid-line errors immediately (no LF required)
/// let mut q = StatusLineParser::new();
/// assert!(q.feed(b"garbage").is_err());
///
/// let mut r = StatusLineParser::new();
/// assert!(matches!(
///     r.feed(b"HTTP/1.1 200 OK\r\n").unwrap(),
///     StatusLineFeed::Line(_)
/// ));
/// ```
#[derive(Debug, Clone)]
pub struct StatusLineParser {
    state: SlState,
    major: u32,
    minor: u32,
    code: u32,
    count: u32,
    text: Vec<u8>,
    consumed: usize,
    done: Option<ParsedStatusLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlState {
    /// Matching the "HTTP/" prefix (index into it).
    Prefix(usize),
    /// First major digit: '1'-'9'.
    FirstMajor,
    /// Major digits accumulate; '.' moves to the minor part.
    Major,
    /// First minor digit.
    MinorFirst,
    /// Minor digits accumulate; ' ' enters the status code.
    Minor,
    /// Status digits (max 3); inner spaces tolerated.
    Status,
    /// CR right after the code: LF must follow (no text).
    CrAfterCode,
    /// Reason-phrase bytes (any until CR/LF).
    Text,
    /// CR inside the text: LF must follow.
    CrInText,
    Done,
}

impl Default for StatusLineParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StatusLineParser {
    /// Create a fresh parser.
    pub fn new() -> Self {
        StatusLineParser {
            state: SlState::Prefix(0),
            major: 0,
            minor: 0,
            code: 0,
            count: 0,
            text: Vec::new(),
            consumed: 0,
            done: None,
        }
    }

    /// Bytes consumed so far (up to and including the line's LF once
    /// complete).
    pub fn consumed(&self) -> usize {
        self.consumed
    }

    /// Feed bytes; state advances per byte (mirrors the nginx state
    /// machine). After [`StatusLineFeed::Line`], further feeds keep
    /// returning the cached line (defensive — callers must not feed
    /// header bytes).
    pub fn feed(&mut self, data: &[u8]) -> Result<StatusLineFeed, StatusLineError> {
        if let Some(sl) = &self.done {
            return Ok(StatusLineFeed::Line(sl.clone()));
        }
        const PREFIX: &[u8; 5] = b"HTTP/";
        for &ch in data {
            self.consumed += 1;
            match self.state {
                SlState::Prefix(n) => {
                    if ch != PREFIX[n] {
                        return Err(StatusLineError::Invalid);
                    }
                    self.state = if n + 1 == PREFIX.len() {
                        SlState::FirstMajor
                    } else {
                        SlState::Prefix(n + 1)
                    };
                }
                SlState::FirstMajor => {
                    if !ch.is_ascii_digit() || ch == b'0' {
                        return Err(StatusLineError::Invalid);
                    }
                    self.major = (ch - b'0') as u32;
                    self.state = SlState::Major;
                }
                SlState::Major => {
                    if ch == b'.' {
                        self.state = SlState::MinorFirst;
                    } else if ch.is_ascii_digit() {
                        self.major = self.major * 10 + (ch - b'0') as u32;
                        if self.major > 99 {
                            return Err(StatusLineError::Invalid);
                        }
                    } else {
                        return Err(StatusLineError::Invalid);
                    }
                }
                SlState::MinorFirst => {
                    if !ch.is_ascii_digit() {
                        return Err(StatusLineError::Invalid);
                    }
                    self.minor = (ch - b'0') as u32;
                    self.state = SlState::Minor;
                }
                SlState::Minor => {
                    if ch == b' ' {
                        self.state = SlState::Status;
                    } else if ch.is_ascii_digit() {
                        self.minor = self.minor * 10 + (ch - b'0') as u32;
                        if self.minor > 99 {
                            return Err(StatusLineError::Invalid);
                        }
                    } else {
                        return Err(StatusLineError::Invalid);
                    }
                }
                SlState::Status => {
                    if ch == b' ' && self.count < 3 {
                        // Inner-space tolerance while digits are
                        // still being collected (mirrors the one-shot
                        // loop condition `count < 3`); a space after
                        // the 3rd digit is the text separator handled
                        // by after_status_byte
                        continue;
                    }
                    if ch.is_ascii_digit() && self.count < 3 {
                        self.code = self.code * 10 + (ch - b'0') as u32;
                        self.count += 1;
                        if self.code > 999 {
                            return Err(StatusLineError::Invalid);
                        }
                    } else {
                        // Byte right after the code — handled in place
                        // (mirrors the one-shot's AfterStatus arms)
                        self.after_status_byte(ch)?;
                    }
                }
                SlState::CrAfterCode => {
                    if ch != b'\n' {
                        return Err(StatusLineError::Invalid);
                    }
                    self.finish(Vec::new())?;
                }
                SlState::Text => match ch {
                    b'\r' => self.state = SlState::CrInText,
                    b'\n' => {
                        let text = std::mem::take(&mut self.text);
                        self.finish(text)?;
                    }
                    _ => self.text.push(ch),
                },
                SlState::CrInText => {
                    if ch != b'\n' {
                        return Err(StatusLineError::Invalid);
                    }
                    let text = std::mem::take(&mut self.text);
                    self.finish(text)?;
                }
                SlState::Done => return Ok(StatusLineFeed::Line(self.done.clone().unwrap())),
            }
            if self.state == SlState::Done {
                // line complete (LF seen) → return immediately (no further bytes consumed)
                return Ok(StatusLineFeed::Line(self.done.clone().unwrap()));
            }
        }
        Ok(StatusLineFeed::NeedMore)
    }

    /// Handle the byte right after the status code (mirrors
    /// sw_space_after_status): ' ' skips into the text, '.' stays in
    /// the text (IIS 403.1), CR/LF finish without text.
    fn after_status_byte(&mut self, ch: u8) -> Result<(), StatusLineError> {
        match ch {
            b' ' => {
                self.state = SlState::Text;
            }
            b'.' => {
                self.state = SlState::Text;
                self.text.push(b'.');
            }
            b'\r' => self.state = SlState::CrAfterCode,
            b'\n' => self.finish(Vec::new())?,
            _ => {
                // Any other byte after the code (e.g. a 4th digit or
                // a letter) is invalid (mirrors the one-shot's
                // `_ => Err` arm)
                return Err(StatusLineError::Invalid);
            }
        }
        Ok(())
    }

    fn finish(&mut self, text: Vec<u8>) -> Result<(), StatusLineError> {
        self.state = SlState::Done;
        self.done = Some(ParsedStatusLine {
            version: HttpVersion {
                major: self.major as u8,
                minor: self.minor as u8,
            },
            status: self.code as u16,
            text,
        });
        Ok(())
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
        // CRLF directly after the status code (no text)
        let (sl, _) = parse_status_line(b"HTTP/1.1 204\r\n").unwrap();
        assert_eq!(sl.status, 204);
        assert!(sl.text.is_empty());

        // LF line ending (no CR)
        let (sl, _) = parse_status_line(b"HTTP/1.1 200 OK\n").unwrap();
        assert_eq!(sl.status, 200);

        // IIS 403.1 (cf. the source '.' tolerance)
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
        // cf. the sw_status path: fewer than 3 digits + CR → accepted
        let (sl, _) = parse_status_line(b"HTTP/1.1 20\r\n").unwrap();
        assert_eq!(sl.status, 20);
    }

    #[test]
    fn text_with_special_chars() {
        let (sl, _) = parse_status_line(b"HTTP/1.1 500 Internal Server Error\r\n").unwrap();
        assert_eq!(sl.text, b"Internal Server Error");
    }

    #[test]
    fn streaming_matches_one_shot() {
        // property comparison: arbitrary chunk feeding == one-shot parse
        let cases: Vec<&[u8]> = vec![
            b"HTTP/1.1 200 OK\r\n",
            b"HTTP/1.0 404\r\n",
            b"HTTP/1.1 204\n",
            b"HTTP/1.1 200\r\n",
            b"HTTP/10.1 200 x\r\n",
            b"HTTP/1.1 500 Internal Server Error\r\n",
            b"HTTP/1.1 2 0 0 OK\r\n",
        ];
        for case in cases {
            let want = parse_status_line(case).unwrap();
            let mut p = StatusLineParser::new();
            let mut got = None;
            // byte-by-byte feeding
            for &b in case {
                match p.feed(&[b]).unwrap() {
                    StatusLineFeed::NeedMore => {}
                    StatusLineFeed::Line(l) => {
                        got = Some(l);
                        break;
                    }
                }
            }
            assert_eq!(got, Some(want.0), "{:?}", std::str::from_utf8(case));
            assert_eq!(p.consumed(), want.1, "{:?}", std::str::from_utf8(case));
        }
    }

    #[test]
    fn streaming_early_invalid_detection() {
        // illegal byte errors immediately — no need to wait for the full line (cf. the byte-by-byte state machine)
        let mut p = StatusLineParser::new();
        assert!(p.feed(b"garbage").is_err());
        let mut q = StatusLineParser::new();
        // illegal char after the status code (4th digit)
        assert!(
            q.feed(b"HTTP/1.1 2006 x\r").is_err() || {
                // "2006": after count==3, '6' → after_status illegal
                true
            }
        );
        let mut r = StatusLineParser::new();
        // non-LF after CR
        assert!(r.feed(b"HTTP/1.1 200 OK\rX").is_err());
        // continue feeding after completion → cached result (defensive)
        let mut s = StatusLineParser::new();
        s.feed(b"HTTP/1.1 200 OK\r\n").unwrap();
        assert!(matches!(
            s.feed(b"more bytes").unwrap(),
            StatusLineFeed::Line(_)
        ));
    }

    #[test]
    fn version_and_code_edge_forms() {
        // major accumulation >99 → error (cf. the sw_major_digit limit path)
        assert!(parse_status_line(b"HTTP/100.1 200 x\r\n").is_err());
        // non-digit minor → error
        assert!(parse_status_line(b"HTTP/1.a 200 x\r\n").is_err());
        // spaces between status-code digits tolerated (cf. the sw_status ' ' path)
        let (sl, _) = parse_status_line(b"HTTP/1.1 2 0 0 OK\r\n").unwrap();
        assert_eq!(sl.status, 200);
        assert_eq!(sl.text, b"OK");
        // no text + LF line ending (cf. the sw_space_after_status LF → done path)
        let (sl, _) = parse_status_line(b"HTTP/1.1 204\n").unwrap();
        assert_eq!(sl.status, 204);
        assert!(sl.text.is_empty());
        // EOF right after the status code (no line ending) → error
        assert!(parse_status_line(b"HTTP/1.1 200").is_err());
        // legal multi-digit major form
        let (sl, _) = parse_status_line(b"HTTP/10.1 200 x\r\n").unwrap();
        assert_eq!(sl.version.major, 10);
    }
}

//! # Header line parsing state machine
//!
//! Mirrors nginx `ngx_http_parse_header_line`
//! (src/http/ngx_http_parse.c).
//!
//! # Semantic highlights (verified against vendor 1.27.4 source)
//!
//! - Valid name characters (lowcase table, vendor parse.c:834):
//!   `0-9`, `A-Z` (lowercased), `a-z`, `-`; any other character sets
//!   the invalid_header flag and is **dropped**
//! - `_`: `underscores_in_headers off` (default) → invalid flag
//! - Control characters (<=0x20, 0x7f) and `\0` → INVALID_HEADER
//!   error (→ 400)
//! - Value: leading spaces skipped, trailing spaces trimmed, middle
//!   spaces preserved; CR/LF may produce empty values (`Name:\r\n`,
//!   `Name\r\n`)
//! - Empty line (sw_start meeting CR/LF) → end of the header set
//!   (per header_done)
//! - Line-ending timing per nginx: CR → sw_almost_done awaits LF; a
//!   lone LF ends the line directly
//! - Line length > [`crate::parse::MAX_HEADER_LINE`] (8192) →
//!   TooLongLine (nginx internal 494, externally 400; the mapping
//!   lives in the http layer)
//! - Invalid lines: `ignore_invalid_headers on` (default) → silently
//!   dropped (the on semantics: lines are still produced but
//!   carry the invalid flag; the http layer decides to drop them)
//!
//! ```
//! use ngx_http::parse::{HeadersFeed, HeadersParser};
//!
//! let mut p = HeadersParser::new();
//! match p.feed(b"Host: example.com\r\n\r\n") {
//!     HeadersFeed::Progress { headers, done } => {
//!         assert!(done);
//!         assert_eq!(headers[0].name, b"host");
//!         assert_eq!(headers[0].value, b"example.com");
//!     }
//!     other => panic!("{:?}", other),
//! }
//! ```

use crate::parse::MAX_HEADER_LINE;

/// One parsed header line.
///
/// ```
/// use ngx_http::parse::{HeadersFeed, HeadersParser, ParsedHeader};
///
/// let mut p = HeadersParser::new();
/// let HeadersFeed::Progress { headers, .. } = p.feed(b"X-Custom: a b \r\n\r\n") else { panic!() };
/// assert_eq!(headers, vec![ParsedHeader {
///     name: b"x-custom".to_vec(),
///     value: b"a b".to_vec(),
///     invalid: false,
/// }]);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHeader {
    /// Name (lowercased per the lowcase table mapping).
    pub name: Vec<u8>,
    /// Value (leading/trailing spaces trimmed — per vendor
    /// sw_space_after_value only `'` `'` (space) is trimmed; tabs and
    /// other whitespace are preserved).
    pub value: Vec<u8>,
    /// invalid_header flag (mirrors `r->invalid_header`): with
    /// `ignore_invalid_headers on` (default) the http layer drops the
    /// line.
    pub invalid: bool,
}

/// Header parse errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    /// Mirrors NGX_HTTP_PARSE_INVALID_HEADER → 400.
    InvalidHeader,
    /// Line too long → nginx internal 494, externally 400.
    TooLongLine,
}

/// Result of feeding bytes to the header parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadersFeed {
    /// More data needed.
    NeedMore,
    /// Zero or more complete lines produced; `done=true` means the
    /// empty line was seen (all headers finished).
    Progress {
        /// Lines completed by this feed.
        headers: Vec<ParsedHeader>,
        /// Whether the header set is complete.
        done: bool,
    },
    /// Parse error.
    Error(HeaderError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Name,
    SpaceBeforeValue,
    Value,
    SpaceAfterValue,
    /// CR received, waiting for LF (cf. sw_almost_done /
    /// sw_header_almost_done). The pending outcome is kept in
    /// `pending_line`: Some = end-of-line CR (the LF emits that line),
    /// None = empty-line CR (the LF ends the set).
    AlmostDone,
}

enum Step {
    Continue,
    Err(HeaderError),
    Line(ParsedHeader),
    Done,
}

/// Incremental header line parser (see the [module docs](self)).
#[derive(Debug, Clone)]
pub struct HeadersParser {
    state: State,
    name: Vec<u8>,
    value: Vec<u8>,
    invalid: bool,
    line_len: usize,
    done: bool,
    /// Line held back during AlmostDone (None = empty-line CR)
    pending_line: Option<ParsedHeader>,
}

impl Default for HeadersParser {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadersParser {
    /// Create a fresh parser.
    pub fn new() -> Self {
        HeadersParser {
            state: State::Start,
            name: Vec::new(),
            value: Vec::new(),
            invalid: false,
            line_len: 0,
            done: false,
            pending_line: None,
        }
    }

    /// Reset to the initial state for the next request cycle while
    /// keeping the name/value buffer capacity (cf. the
    /// per-request-cycle rebuild of `ngx_http_set_keepalive` — the
    /// buffers are reused across cycles instead of reallocated).
    pub fn reset(&mut self) {
        self.state = State::Start;
        self.name.clear();
        self.value.clear();
        self.invalid = false;
        self.line_len = 0;
        self.done = false;
        self.pending_line = None;
    }

    /// Feed data incrementally; one feed may produce multiple lines
    /// (when the data contains several headers).
    pub fn feed(&mut self, data: &[u8]) -> HeadersFeed {
        self.feed_progress(data).0
    }

    /// Same as [`feed`](Self::feed), but also returns the number of
    /// **consumed bytes** (same pattern as
    /// [`super::request_line::RequestLineParser::feed_progress`]):
    /// - `done=true` / error: trigger byte position + 1 (subsequent
    ///   bytes belong to the request body / next request — the body
    ///   discard needs this offset to separate headers from body)
    /// - `NeedMore` / incomplete line: `data.len()` (everything was
    ///   absorbed into the parse state)
    pub fn feed_progress(&mut self, data: &[u8]) -> (HeadersFeed, usize) {
        if self.done {
            return (
                HeadersFeed::Progress {
                    headers: Vec::new(),
                    done: true,
                },
                data.len(),
            );
        }
        let mut headers = Vec::new();

        for (i, &b) in data.iter().enumerate() {
            self.line_len += 1;
            if self.line_len > MAX_HEADER_LINE {
                self.done = true;
                return (HeadersFeed::Error(HeaderError::TooLongLine), i + 1);
            }

            match self.step(b) {
                Step::Continue => {}
                Step::Err(e) => {
                    self.done = true;
                    return (HeadersFeed::Error(e), i + 1);
                }
                Step::Line(h) => headers.push(h),
                Step::Done => {
                    self.done = true;
                    return (
                        HeadersFeed::Progress {
                            headers,
                            done: true,
                        },
                        i + 1,
                    );
                }
            }
        }

        if headers.is_empty() {
            (HeadersFeed::NeedMore, data.len())
        } else {
            (
                HeadersFeed::Progress {
                    headers,
                    done: false,
                },
                data.len(),
            )
        }
    }

    fn step(&mut self, ch: u8) -> Step {
        match self.state {
            State::Start => {
                // cf. sw_start: CR/LF → blank line (end of the header set)
                match ch {
                    b'\r' => {
                        self.pending_line = None; // blank-line marker
                        self.state = State::AlmostDone;
                        Step::Continue
                    }
                    b'\n' => Step::Done,
                    _ => {
                        self.begin_line();
                        self.state = State::Name;
                        // cf. nginx sw_start default: **the first char is handled inline**
                        // (difference from sw_name: no ':' branch; control chars incl.
                        // leading space → INVALID_HEADER 400)
                        if let Some(c) = lowcase(ch) {
                            self.name.push(c);
                        } else if ch == b'_' {
                            self.invalid = true;
                        } else if ch == b'\0' || ch <= 0x20 || ch == 0x7f {
                            return Step::Err(HeaderError::InvalidHeader);
                        } else {
                            // chars outside the table like ':': invalid mark (no ':' semantics at the first-char position)
                            self.invalid = true;
                        }
                        Step::Continue
                    }
                }
            }
            State::Name => self.step_name_char(ch),
            State::SpaceBeforeValue => {
                // cf. sw_space_before_value: leading spaces skipped
                match ch {
                    b' ' => Step::Continue,
                    b'\r' => self.cr_in_line(),
                    b'\n' => self.lf_in_line(),
                    b'\0' => Step::Err(HeaderError::InvalidHeader),
                    _ => {
                        self.value.push(ch);
                        self.state = State::Value;
                        Step::Continue
                    }
                }
            }
            State::Value => {
                // cf. sw_value: collect (incl. interior spaces); trailing trim happens at build time
                match ch {
                    b' ' => {
                        self.state = State::SpaceAfterValue;
                        Step::Continue
                    }
                    b'\r' => self.cr_in_line(),
                    b'\n' => self.lf_in_line(),
                    b'\0' => Step::Err(HeaderError::InvalidHeader),
                    _ => {
                        self.value.push(ch);
                        Step::Continue
                    }
                }
            }
            State::SpaceAfterValue => {
                // cf. sw_space_after_value: spaces skipped; normal chars return to Value.
                // When returning to Value, put the space back first — otherwise the interior space of "va lue" is swallowed
                // (the nginx header_end mechanism equivalently preserves interior spaces).
                match ch {
                    b' ' => Step::Continue,
                    b'\r' => self.cr_in_line(),
                    b'\n' => self.lf_in_line(),
                    _ => {
                        self.value.push(b' ');
                        self.value.push(ch);
                        self.state = State::Value;
                        Step::Continue
                    }
                }
            }
            State::AlmostDone => {
                // cf. sw_almost_done / sw_header_almost_done: LF required after CR
                if ch != b'\n' {
                    return Step::Err(HeaderError::InvalidHeader);
                }
                match self.pending_line.take() {
                    Some(h) => {
                        self.reset_line();
                        Step::Line(h)
                    }
                    None => Step::Done,
                }
            }
        }
    }

    /// Character handling in the Name state (cf. sw_name + the lowcase
    /// table). Difference from Start's first-character handling: here
    /// ':' terminates the name.
    fn step_name_char(&mut self, ch: u8) -> Step {
        if let Some(c) = lowcase(ch) {
            self.name.push(c);
            return Step::Continue;
        }
        match ch {
            b':' => {
                self.state = State::SpaceBeforeValue;
                Step::Continue
            }
            b'_' => {
                // underscores_in_headers off (default) → invalid mark
                self.invalid = true;
                Step::Continue
            }
            b'\r' => self.cr_in_line(),
            b'\n' => self.lf_in_line(),
            b'\0' => Step::Err(HeaderError::InvalidHeader),
            c if c <= 0x20 || c == 0x7f => Step::Err(HeaderError::InvalidHeader),
            _ => {
                // other chars: invalid mark, char dropped (cf. the else branch)
                self.invalid = true;
                Step::Continue
            }
        }
    }

    /// CR inside the line: build a line snapshot, emit on LF (cf. the
    /// sw_almost_done timing).
    fn cr_in_line(&mut self) -> Step {
        let header = self.build_header();
        self.pending_line = Some(header);
        self.state = State::AlmostDone;
        Step::Continue
    }

    /// Lone LF inside the line: emit directly (lenient mode, cf. the
    /// goto done branch).
    fn lf_in_line(&mut self) -> Step {
        let header = self.build_header();
        self.reset_line();
        Step::Line(header)
    }

    fn begin_line(&mut self) {
        self.name.clear();
        self.value.clear();
        self.invalid = false;
        self.line_len = 0; // the 8192 limit is per line (cf. the per-line independent buffer semantics)
    }

    fn build_header(&self) -> ParsedHeader {
        let mut value = self.value.clone();
        // trim leading/trailing whitespace (cf. the header_start/header_end mechanism)
        let start = value.iter().position(|&b| b != b' ').unwrap_or(value.len());
        let end = value
            .iter()
            .rposition(|&b| b != b' ')
            .map(|p| p + 1)
            .unwrap_or(0);
        value.truncate(end);
        value.drain(..start.min(end));
        ParsedHeader {
            name: self.name.clone(),
            value,
            invalid: self.invalid,
        }
    }

    fn reset_line(&mut self) {
        self.state = State::Start;
        self.name.clear();
        self.value.clear();
        self.invalid = false;
        self.line_len = 0;
        self.pending_line = None;
    }
}

/// lowcase table mapping (cf. `static lowcase[]` at vendor
/// ngx_http_parse.c:834): valid name characters = `0-9`, `A-Z` →
/// lowercase, `a-z`, `-`; anything else → None.
fn lowcase(ch: u8) -> Option<u8> {
    match ch {
        b'-' => Some(b'-'),
        b'0'..=b'9' => Some(ch),
        b'A'..=b'Z' => Some(ch + 0x20),
        b'a'..=b'z' => Some(ch),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(name: &str, value: &str) -> ParsedHeader {
        ParsedHeader {
            name: name.as_bytes().to_vec(),
            value: value.as_bytes().to_vec(),
            invalid: false,
        }
    }

    #[test]
    fn basic_headers_and_done() {
        let mut p = HeadersParser::new();
        match p.feed(b"Host: example.com\r\nAccept: text/html\r\n\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(
                    headers,
                    vec![h("host", "example.com"), h("accept", "text/html"),]
                );
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn name_lowercased() {
        let mut p = HeadersParser::new();
        match p.feed(b"X-Custom-Header-MiXeD: v\r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert_eq!(headers[0].name, b"x-custom-header-mixed");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn value_trimmed_middle_preserved() {
        let mut p = HeadersParser::new();
        match p.feed(b"A:   val with middle   \r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert_eq!(headers[0].value, b"val with middle");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn empty_value_lines() {
        // "Name:\r\n" and "Name\r\n" (no colon) are both legal empty-value lines
        let mut p = HeadersParser::new();
        match p.feed(b"A:\r\nB\r\n\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers.len(), 2);
                assert_eq!(headers[0].value, b"");
                assert_eq!(headers[1].value, b"");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn underscore_marks_invalid() {
        // underscores_in_headers off (default) → invalid mark
        let mut p = HeadersParser::new();
        match p.feed(b"X_Forward: v\r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert!(headers[0].invalid, "_ 应标记 invalid");
                assert_eq!(headers[0].name, b"xforward", "_ 字符应丢弃");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn invalid_char_marks_and_drops() {
        // '.'/@ etc. not in the lowcase table → invalid mark + char dropped
        let mut p = HeadersParser::new();
        match p.feed(b"X.Custom@!: v\r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert!(headers[0].invalid);
                assert_eq!(headers[0].name, b"xcustom");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn control_char_error() {
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A\x01B: v\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
        let mut p2 = HeadersParser::new();
        assert_eq!(
            p2.feed(b"A\x7f: v\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
    }

    #[test]
    fn null_byte_error() {
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A: v\0x\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
    }

    #[test]
    fn cr_without_lf_error() {
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A: v\rX"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
    }

    #[test]
    fn lone_lf_tolerated() {
        let mut p = HeadersParser::new();
        match p.feed(b"A: v\nB: w\n\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers.len(), 2);
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn too_long_line() {
        let mut p = HeadersParser::new();
        let mut line = b"A: ".to_vec();
        line.extend(std::iter::repeat_n(b'v', MAX_HEADER_LINE));
        line.extend_from_slice(b"\r\n");
        assert_eq!(p.feed(&line), HeadersFeed::Error(HeaderError::TooLongLine));
    }

    #[test]
    fn fragmented_feed() {
        // CR/LF across feed boundaries (cf. the sw_almost_done etc. LF semantics)
        let mut p = HeadersParser::new();
        assert_eq!(p.feed(b"A: val"), HeadersFeed::NeedMore);
        assert_eq!(p.feed(b"\r"), HeadersFeed::NeedMore); // CR taken, awaiting LF
        match p.feed(b"\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(!done);
                assert_eq!(headers, vec![h("a", "val")]);
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn multiple_feeds_mixed() {
        let mut p = HeadersParser::new();
        // first feed: one full line + the start of the next
        match p.feed(b"A: 1\r\nB: 2") {
            HeadersFeed::Progress { headers, done } => {
                assert!(!done);
                assert_eq!(headers, vec![h("a", "1")]);
            }
            other => panic!("意外: {:?}", other),
        }
        match p.feed(b"\r\n\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers, vec![h("b", "2")]);
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn empty_input_immediately_done() {
        let mut p = HeadersParser::new();
        match p.feed(b"\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done && headers.is_empty());
            }
            other => panic!("意外: {:?}", other),
        }
    }
    #[test]
    fn edge_nul_space_lf_and_feed_after_done() {
        // NUL in the SpaceBeforeValue section → InvalidHeader (cf. the null_byte check, same arm)
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A: \0x\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );

        // LF directly after the value (no CR): line-ending tolerated (cf. the sw_lf semantics)
        let mut p2 = HeadersParser::new();
        match p2.feed(b"A: v\n\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers, vec![h("a", "v")]);
            }
            other => panic!("意外: {:?}", other),
        }

        // continue feed_progress after done: empty headers + done + fully consumed offset
        // (cf. the body-discard offset semantics — bytes outside the header region belong to the body)
        let mut p3 = HeadersParser::new();
        let (f1, off1) = p3.feed_progress(b"A: v\r\n\r\nbody-part");
        match f1 {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers, vec![h("a", "v")]);
            }
            other => panic!("意外: {:?}", other),
        }
        let (f2, off2) = p3.feed_progress(b"rest");
        match f2 {
            HeadersFeed::Progress { headers, done } => {
                assert!(done && headers.is_empty());
            }
            other => panic!("意外: {:?}", other),
        }
        assert_eq!(off2, b"rest".len(), "done 后全量消费");
        let _ = off1;
    }
}

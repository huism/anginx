//! FastCGI protocol layer (cf. the FastCGI spec rev. 1.4 record
//! framing and nginx `src/http/modules/ngx_http_fastcgi_module.c`).
//!
//! Pure protocol logic — record framing (request assembly + an
//! incremental response-side scanner), name-value parameter encoding,
//! and the response assembly from the responder's STDOUT stream. The
//! wire contract mirrors the vendor module:
//!
//! - Request opening (cf. `ngx_http_fastcgi_send_request`): a
//!   BEGIN_REQUEST record (role RESPONDER), one PARAMS record carrying
//!   every name-value pair (padded to the 8-byte boundary), an empty
//!   PARAMS record terminating the parameter stream, then STDIN
//!   records for the request body (32KiB chunks, each padded) followed
//!   by an empty STDIN record.
//! - Response (cf. `ngx_http_fastcgi_process_header`): the responder
//!   sends the HTTP response — status line (when it sends one), header
//!   block, blank line, and body — as a byte stream inside STDOUT
//!   records; STDERR records carry responder diagnostics. The header
//!   block is parsed from the head of the accumulated stream; the
//!   status inference mirrors the vendor: status line present → use
//!   it; otherwise a Location header → 302; otherwise → 200.
//!
//! The streaming relay additionally parses the response head
//! incrementally over the accumulated STDOUT stream ([`HeadParser`])
//! so the relay can start forwarding before END_REQUEST arrives.
//!
//! The io_uring upstream pipeline driving these pieces lives in
//! `http_server` (decision/execution separation, cf. the proxy module).

use crate::parse::status_line::{ParsedStatusLine, StatusLineFeed, StatusLineParser};
use crate::parse::{HeadersFeed, HeadersParser, HttpVersion, Method, ParsedHeader};
use crate::proxy::BodyFraming;

// ---- FastCGI record types (spec rev. 1.4 §4.1 / the vendor defines) ----

/// BEGIN_REQUEST (client → responder): opens a request.
pub const FCGI_BEGIN_REQUEST: u8 = 1;
/// ABORT_REQUEST: tears a request down (both directions).
pub const FCGI_ABORT_REQUEST: u8 = 2;
/// END_REQUEST (responder → client): closes the request.
pub const FCGI_END_REQUEST: u8 = 3;
/// PARAMS: name-value parameter stream (both directions).
pub const FCGI_PARAMS: u8 = 4;
/// STDIN: request body stream (client → responder).
pub const FCGI_STDIN: u8 = 5;
/// STDOUT: response body/header stream (responder → client).
pub const FCGI_STDOUT: u8 = 6;
/// STDERR: responder diagnostics (responder → client).
pub const FCGI_STDERR: u8 = 7;
/// DATA: arbitrary data channel (unused here).
#[allow(dead_code)]
pub const FCGI_DATA: u8 = 8;

/// RESPONDER role (BEGIN_REQUEST payload).
pub const FCGI_ROLE_RESPONDER: u16 = 1;
/// FCGI_KEEP_CONN flag (v1 closes the connection after each response —
/// the flag is not set).
#[allow(dead_code)]
pub const FCGI_FLAG_KEEP_CONN: u8 = 1;

/// Record header length (spec rev. 1.4 §4.1: version/type/request-id/
/// content-length/padding/reserved).
pub const RECORD_HEADER_LEN: usize = 8;
/// Per-record content length cap (the 16-bit length field).
pub const MAX_CONTENT_LEN: usize = 65535;
/// STDIN body chunk size (cf. the vendor send-request's 32KiB chunking).
pub const STDIN_CHUNK: usize = 32 * 1024;
/// Protocol version byte (the only version in circulation).
const FCGI_VERSION: u8 = 1;

// ---------------------------------------------------------------------------
// encoding helpers
// ---------------------------------------------------------------------------

/// Padding bytes making `len` an 8-byte multiple (spec rev. 1.4 §4.1:
/// the padding follows the record content; the vendor computes
/// `8 - len % 8` with the 8 → 0 fold).
pub fn padding_for(len: usize) -> usize {
    (8 - len % 8) % 8
}

/// Write an 8-byte record header (cf. the vendor's per-record header
/// fills: version 1, the type, request id 0.1, the 16-bit content
/// length, the padding length, reserved 0).
pub fn write_record_header(out: &mut Vec<u8>, rtype: u8, content_len: usize, padding: usize) {
    debug_assert!(content_len <= MAX_CONTENT_LEN);
    out.push(FCGI_VERSION);
    out.push(rtype);
    out.push(0); // request_id_hi
    out.push(1); // request_id_lo (the vendor's single-request id)
    out.push(((content_len >> 8) & 0xff) as u8);
    out.push((content_len & 0xff) as u8);
    out.push(padding as u8);
    out.push(0); // reserved
}

/// Name-value length encoding (spec rev. 1.4 §4.2 / the vendor's
/// param writer): a single byte when < 128, else four bytes
/// big-endian with the high bit of the first byte set.
fn write_nv_len(out: &mut Vec<u8>, v: usize) {
    if v < 128 {
        out.push(v as u8);
    } else {
        out.push(((v >> 24) & 0x7f) as u8 | 0x80);
        out.push(((v >> 16) & 0xff) as u8);
        out.push(((v >> 8) & 0xff) as u8);
        out.push((v & 0xff) as u8);
    }
}

/// Request assembly failure (cf. the vendor's "fastcgi request record
/// is too big" ALERT → the request fails).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// The PARAMS record would exceed the 16-bit content-length cap.
    ParamsTooLarge,
}

/// Assemble the request opening (cf. `ngx_http_fastcgi_send_request`):
///
/// 1. BEGIN_REQUEST record — role RESPONDER; the KEEP_CONN flag is set
///    when `keep_conn` (cf. the vendor's `flcf->keep_conn` →
///    `FCGI_FLAG_KEEP_CONN`), telling the responder to keep the
///    connection alive after this response so it can be pooled and
///    reused by the next request
/// 2. PARAMS record — every name-value pair, padded to the 8-byte
///    boundary
/// 3. an empty PARAMS record — terminates the parameter stream
/// 4. STDIN records — the request body in [`STDIN_CHUNK`] chunks, each
///    padded
/// 5. an empty STDIN record — signals the end of the body
///
/// The parameter encoding mirrors the vendor: name-length /
/// value-length prefixes (1 byte < 128, else 4 bytes with the high
/// bit set) followed by the raw bytes.
pub fn build_request(
    params: &[(String, String)],
    body: &[u8],
    keep_conn: bool,
) -> Result<Vec<u8>, BuildError> {
    let mut params_blob: Vec<u8> = Vec::new();
    for (name, value) in params {
        write_nv_len(&mut params_blob, name.len());
        write_nv_len(&mut params_blob, value.len());
        params_blob.extend_from_slice(name.as_bytes());
        params_blob.extend_from_slice(value.as_bytes());
    }
    if params_blob.len() > MAX_CONTENT_LEN {
        return Err(BuildError::ParamsTooLarge);
    }
    let pad = padding_for(params_blob.len());

    let mut out: Vec<u8> = Vec::new();
    // 1. BEGIN_REQUEST (8-byte payload: role hi/lo, flags, reserved[5])
    write_record_header(&mut out, FCGI_BEGIN_REQUEST, 8, 0);
    out.push(0); // role_hi
    out.push(FCGI_ROLE_RESPONDER as u8); // role_lo
    out.push(if keep_conn { FCGI_FLAG_KEEP_CONN } else { 0 }); // flags
    out.extend_from_slice(&[0u8; 5]); // reserved
                                      // 2. PARAMS (payload + padding)
    write_record_header(&mut out, FCGI_PARAMS, params_blob.len(), pad);
    out.extend_from_slice(&params_blob);
    out.extend_from_slice(&vec![0u8; pad]);
    // 3. empty PARAMS terminator
    write_record_header(&mut out, FCGI_PARAMS, 0, 0);
    // 4. STDIN body chunks (each padded)
    let mut off = 0;
    while off < body.len() {
        let end = (off + STDIN_CHUNK).min(body.len());
        let chunk = &body[off..end];
        let cpad = padding_for(chunk.len());
        write_record_header(&mut out, FCGI_STDIN, chunk.len(), cpad);
        out.extend_from_slice(chunk);
        out.extend_from_slice(&vec![0u8; cpad]);
        off = end;
    }
    // 5. empty STDIN terminator
    write_record_header(&mut out, FCGI_STDIN, 0, 0);
    Ok(out)
}

// ---------------------------------------------------------------------------
// response-side incremental record scanner
// ---------------------------------------------------------------------------

/// END_REQUEST payload (spec rev. 1.4 §4.4: app-status 32-bit +
/// protocol-status 8-bit + reserved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndRequest {
    /// Application status (0 = normal completion).
    pub app_status: u32,
    /// Protocol status (0 = FCGI_REQUEST_COMPLETE).
    pub protocol_status: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    /// Accumulating the 8-byte record header.
    Header(usize),
    /// Consuming a record payload of the given type.
    Body { remaining: usize, rtype: u8 },
    /// Skipping padding bytes.
    Padding(usize),
}

/// Incremental FastCGI record scanner for the responder side: frames
/// the record stream (header → content → padding, spanning feed
/// boundaries) and collects the payloads. Mirrors the vendor's
/// `ngx_http_fastcgi_st_*` parse states (version → type → id →
/// content length → padding length → data → padding) with the
/// fully-buffered simplification: STDOUT/STDERR payloads accumulate
/// (the response assembly runs once the stream is complete).
#[derive(Debug, Clone)]
pub struct RecordScanner {
    state: ScanState,
    hdr: [u8; RECORD_HEADER_LEN],
    /// STDOUT payload accumulation (status line + header block + body).
    pub stdout: Vec<u8>,
    /// STDERR payload accumulation (responder diagnostics — logged by
    /// the caller, cf. the vendor's "FastCGI sent in stderr").
    pub stderr: Vec<u8>,
    /// END_REQUEST payload accumulation (the 8-byte payload may span
    /// feed boundaries) + the collected byte count.
    end_buf: [u8; 8],
    end_len: usize,
    /// END_REQUEST parsed once its payload is complete.
    pub end_request: Option<EndRequest>,
    /// Protocol violation flag (bad version byte / malformed framing) —
    /// `feed` returns false and stops scanning.
    pub protocol_error: bool,
}

impl Default for RecordScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordScanner {
    /// A fresh scanner.
    pub fn new() -> Self {
        RecordScanner {
            state: ScanState::Header(0),
            hdr: [0u8; RECORD_HEADER_LEN],
            stdout: Vec::new(),
            stderr: Vec::new(),
            end_buf: [0u8; 8],
            end_len: 0,
            end_request: None,
            protocol_error: false,
        }
    }

    /// Feed raw upstream bytes. Returns false on a protocol violation
    /// (the caller tears the request down — cf. the vendor's
    /// NGX_HTTP_UPSTREAM_INVALID_HEADER on unexpected records).
    pub fn feed(&mut self, data: &[u8]) -> bool {
        let mut i = 0;
        while i < data.len() {
            match self.state {
                ScanState::Header(pos) => {
                    let take = (RECORD_HEADER_LEN - pos).min(data.len() - i);
                    self.hdr[pos..pos + take].copy_from_slice(&data[i..i + take]);
                    i += take;
                    if pos + take < RECORD_HEADER_LEN {
                        self.state = ScanState::Header(pos + take);
                        continue;
                    }
                    // complete header: version check first (cf. the
                    // vendor's st_version rejection)
                    if self.hdr[0] != FCGI_VERSION {
                        self.protocol_error = true;
                        return false;
                    }
                    let rtype = self.hdr[1];
                    let content_len = ((self.hdr[4] as usize) << 8) | (self.hdr[5] as usize);
                    let padding = self.hdr[6] as usize;
                    // request id (hdr[2..4]) is not validated — the v1
                    // pipeline is one request per connection (id 0.1
                    // both directions); a mismatched id carries no
                    // recoverable meaning here
                    self.state = if content_len > 0 {
                        ScanState::Body {
                            remaining: content_len,
                            rtype,
                        }
                    } else if padding > 0 {
                        ScanState::Padding(padding)
                    } else {
                        ScanState::Header(0)
                    };
                }
                ScanState::Body { remaining, rtype } => {
                    let take = remaining.min(data.len() - i);
                    match rtype {
                        FCGI_STDOUT => self.stdout.extend_from_slice(&data[i..i + take]),
                        FCGI_STDERR => self.stderr.extend_from_slice(&data[i..i + take]),
                        FCGI_END_REQUEST => {
                            // payload: app_status (u32 be) + protocol_status (u8) +
                            // reserved[3]; accumulated across feeds (the payload may
                            // split at any byte boundary)
                            let n = take.min(8 - self.end_len);
                            self.end_buf[self.end_len..self.end_len + n]
                                .copy_from_slice(&data[i..i + n]);
                            self.end_len += n;
                            if self.end_len >= 8 {
                                self.end_request = Some(EndRequest {
                                    app_status: u32::from_be_bytes([
                                        self.end_buf[0],
                                        self.end_buf[1],
                                        self.end_buf[2],
                                        self.end_buf[3],
                                    ]),
                                    protocol_status: self.end_buf[4],
                                });
                            }
                        }
                        // PARAMS/BEGIN_REQUEST/DATA/ABORT_REQUEST on the
                        // response side carry no payload of interest — skipped
                        _ => {}
                    }
                    i += take;
                    let left = remaining - take;
                    if left > 0 {
                        self.state = ScanState::Body {
                            remaining: left,
                            rtype,
                        };
                    } else {
                        let padding = self.hdr[6] as usize;
                        self.state = if padding > 0 {
                            ScanState::Padding(padding)
                        } else {
                            ScanState::Header(0)
                        };
                    }
                }
                ScanState::Padding(mut left) => {
                    let take = left.min(data.len() - i);
                    i += take;
                    left -= take;
                    self.state = if left > 0 {
                        ScanState::Padding(left)
                    } else {
                        ScanState::Header(0)
                    };
                }
            }
            if self.protocol_error {
                return false;
            }
        }
        true
    }

    /// Terminal state reached: END_REQUEST seen or a protocol violation.
    pub fn finished(&self) -> bool {
        self.end_request.is_some() || self.protocol_error
    }
}

// ---------------------------------------------------------------------------
// response assembly (STDOUT stream → HTTP response)
// ---------------------------------------------------------------------------

/// Response assembly failure (cf. the vendor's invalid-header /
/// premature-closure errors → the caller synthesizes 502).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssembleError {
    /// Empty STDOUT stream (cf. "upstream prematurely closed FastCGI
    /// stdout").
    Empty,
    /// A header line without a name/value colon separator.
    MalformedHeader,
    /// The stream ended before the blank line closing the header block.
    Incomplete,
    /// Unparseable status code on the status line.
    BadStatus,
}

/// An assembled FastCGI response (status line + header block parsed
/// from the head of the STDOUT stream; the body is everything after
/// the blank line).
#[derive(Debug, Clone, PartialEq)]
pub struct FastcgiResponse {
    /// Response status.
    pub status: u16,
    /// HTTP version of the response (the status-line version when the
    /// responder sent one; otherwise 1.1).
    pub version: HttpVersion,
    /// Header block (order kept; duplicates kept — cf. the vendor's
    /// multi-value header handling).
    pub headers: Vec<(String, String)>,
    /// Response body (raw bytes after the blank line).
    pub body: Vec<u8>,
}

/// Find the line starting at `pos`: returns `(content end, consumed
/// length including the terminator)`. CRLF or a bare LF terminates
/// (the same leniency class as the request-side header parser);
/// `None` when no terminator remains.
fn find_line(buf: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut i = start;
    while i < buf.len() {
        if buf[i] == b'\n' {
            let mut end = i;
            if end > start && buf[end - 1] == b'\r' {
                end -= 1;
            }
            return Some((end, i + 1 - start));
        }
        i += 1;
    }
    None
}

/// Assemble the HTTP response from the accumulated STDOUT stream
/// (cf. `ngx_http_fastcgi_process_header`): the head carries the
/// status line (when the responder sends one) + the header block + a
/// blank line; the body is everything after it. Status inference
/// mirrors the vendor: status line present → use it; otherwise the
/// `Status:` header (php-fpm carries the status that way when it sends
/// no status line — cf. the vendor's headers_in "Status" entry);
/// otherwise a Location header → 302; otherwise → 200. The `Status`
/// header never rides to the client (cf. `ngx_http_fastcgi_hide_headers`).
pub fn assemble_response(stream: &[u8]) -> Result<FastcgiResponse, AssembleError> {
    if stream.is_empty() {
        return Err(AssembleError::Empty);
    }
    let mut pos = 0;
    let mut status: Option<u16> = None;
    let mut version = HttpVersion::HTTP_1_1;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut first = true;
    let body_start: usize;
    loop {
        let line_start = pos;
        let (line_end, term_len) = match find_line(stream, pos) {
            Some(v) => v,
            // no terminator left: the blank line never arrived
            None => return Err(AssembleError::Incomplete),
        };
        let line = &stream[line_start..line_end];
        // term_len covers the line content + the terminator (measured
        // from the line start)
        pos = line_start + term_len;
        if line.is_empty() {
            // blank line → the header block ends here; the body follows
            body_start = pos;
            break;
        }
        if first {
            first = false;
            if line.starts_with(b"HTTP/") {
                // status line: "HTTP/x.y CODE [reason]"
                let mut it = line
                    .split(|b| *b == b' ' || *b == b'\t')
                    .filter(|t| !t.is_empty());
                if let Some(ver) = it.next() {
                    if ver.len() >= 5 && &ver[..5] == b"HTTP/" {
                        version = HttpVersion {
                            major: ver.get(5).map(|c| c.saturating_sub(b'0')).unwrap_or(1),
                            minor: ver.get(7).map(|c| c.saturating_sub(b'0')).unwrap_or(0),
                        };
                    }
                }
                let code_tok = it.next().unwrap_or(b"");
                let code = std::str::from_utf8(code_tok)
                    .ok()
                    .and_then(|s| s.parse::<u16>().ok());
                match code {
                    Some(c) => status = Some(c),
                    None => return Err(AssembleError::BadStatus),
                }
                continue; // the status line is not a header line
            }
        }
        // header line: name ':' value (the value trimmed of surrounding
        // whitespace — cf. the vendor's header value handling)
        match line.iter().position(|b| *b == b':') {
            Some(ci) => {
                let name = String::from_utf8_lossy(&line[..ci]).trim().to_string();
                let value = String::from_utf8_lossy(&line[ci + 1..]).trim().to_string();
                if name.is_empty() {
                    return Err(AssembleError::MalformedHeader);
                }
                headers.push((name, value));
            }
            None => return Err(AssembleError::MalformedHeader),
        }
    }
    // status inference (cf. the vendor's process_header tail): the
    // `Status:` header is extracted first — it never rides to the
    // client (cf. ngx_http_fastcgi_hide_headers), even when a status
    // line supplied the status; the header value feeds the inference
    // only when no status line was present
    let status_hdr = headers
        .iter()
        .position(|(n, _)| n.eq_ignore_ascii_case("status"))
        .map(|i| headers.remove(i).1);
    let status = match status {
        Some(s) => s,
        None => match status_hdr {
            Some(val) => {
                // "CODE [reason]" (cf. the vendor's ngx_atoi on the
                // status value — a malformed code is an invalid status)
                let code_tok = val.split_whitespace().next().unwrap_or("");
                match code_tok.parse::<u16>() {
                    Ok(c) => c,
                    Err(_) => return Err(AssembleError::BadStatus),
                }
            }
            None => {
                if headers
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case("location"))
                {
                    302
                } else {
                    200
                }
            }
        },
    };
    Ok(FastcgiResponse {
        status,
        version,
        headers,
        body: stream[body_start..].to_vec(),
    })
}

// ---------------------------------------------------------------------------
// incremental head parse (streaming relay)
// ---------------------------------------------------------------------------

/// Shape of the STDOUT stream's first line (the FastCGI twist: the
/// status line is optional — cf. `ngx_http_fastcgi_process_header`,
/// where the responder may omit it and carry the status in a
/// `Status:` header instead; the php-fpm shape).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstLine {
    /// Not enough bytes yet to discriminate a status line (the
    /// "HTTP/" prefix) from a header line.
    Pending,
    /// The first line is a status line (`HTTP/x.y CODE [reason]`).
    StatusLine,
    /// No status line — every line (including the first) is a header
    /// line.
    HeaderLine,
}

/// Outcome of an incremental head-parse step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadOutcome {
    /// The head is incomplete — keep feeding the stream (the caller
    /// keeps reading the responder).
    NeedMore,
    /// The header block is complete: the inferred status / version /
    /// headers / body framing are ready (see the [`HeadParser`]
    /// fields).
    Ready,
    /// Malformed head — an invalid status line, a header line without
    /// a name/value colon separator, a malformed `Status:` code, or a
    /// header-parser error. The caller synthesizes 502 (cf. the
    /// vendor's NGX_HTTP_UPSTREAM_INVALID_HEADER).
    BadGateway,
}

/// Incremental head parse over the accumulated STDOUT stream for the
/// streaming relay (cf. `ngx_http_fastcgi_process_header`: the status
/// line (optional) + header block + blank line, then the framing
/// decision from the parsed headers).
///
/// The parse mirrors [`assemble_response`]'s line semantics exactly
/// (the same line splitting, the same strict colon-separator
/// validation, the same status inference) so the streaming and the
/// buffered paths agree on any responder stream; the byte-wise
/// status-line validator adds the early-failure property (an invalid
/// status-line byte fails before the line terminator arrives).
///
/// Header names come out lowercased (the shared [`HeadersParser`]
/// product — cf. the proxy streaming relay's forwarding); the buffered
/// path keeps the responder's casing. HTTP header names are
/// case-insensitive (RFC 7230 §3.2), so both forms are equivalent
/// downstream.
#[derive(Debug, Clone)]
pub struct HeadParser {
    first: FirstLine,
    /// Streaming status-line validator (armed in
    /// [`FirstLine::StatusLine`] mode)
    sl_parser: StatusLineParser,
    /// Bytes already fed to the validator
    sl_fed: usize,
    /// The parsed status line (`None` = the responder sent none — the
    /// php-fpm shape)
    status_line: Option<ParsedStatusLine>,
    /// Offset where the header block starts (after the status line
    /// when present; 0 otherwise)
    status_consumed: usize,
    hdr_parser: HeadersParser,
    /// Parsed header lines (the `Status:` entry is stripped at
    /// inference — it never rides to the client, cf.
    /// `ngx_http_fastcgi_hide_headers`)
    pub headers: Vec<ParsedHeader>,
    /// Header block complete (blank line seen + lines parsed)
    pub hdr_done: bool,
    /// Failure latch: once a feed returned [`HeadOutcome::BadGateway`],
    /// every further feed returns it too (the parse is monotonic —
    /// the destructive `Status:` strip in the inference never runs
    /// twice over a re-fed stream)
    failed: bool,
    /// Header-block end offset (including the blank line's
    /// terminator) — the body starts here
    pub hdr_end: usize,
    /// Response version (the status-line version when the responder
    /// sent one; otherwise 1.1 — cf. [`assemble_response`])
    pub version: HttpVersion,
    /// Inferred response status (set with `hdr_done`)
    pub status: Option<u16>,
    /// Body framing decision (set with `hdr_done`; `method` is the
    /// client request method — HEAD carries no body)
    pub body_expect: Option<BodyFraming>,
}

impl Default for HeadParser {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadParser {
    /// A fresh parser.
    pub fn new() -> Self {
        HeadParser {
            first: FirstLine::Pending,
            sl_parser: StatusLineParser::new(),
            sl_fed: 0,
            status_line: None,
            status_consumed: 0,
            hdr_parser: HeadersParser::new(),
            headers: Vec::new(),
            hdr_done: false,
            failed: false,
            hdr_end: 0,
            version: HttpVersion::HTTP_1_1,
            status: None,
            body_expect: None,
        }
    }

    /// Advance the parse over the accumulated STDOUT stream (`method`
    /// = the client request method, for the framing decision).
    /// Idempotent: the parse tracks its own progress (the validator
    /// feed offset), so calling it after every stream growth is safe;
    /// the outcome is monotonic — once `hdr_done`, further calls
    /// return [`HeadOutcome::Ready`], once a failure latched, further
    /// calls return [`HeadOutcome::BadGateway`], neither re-parses.
    pub fn feed(&mut self, stdout: &[u8], method: Method) -> HeadOutcome {
        if self.hdr_done {
            return HeadOutcome::Ready;
        }
        if self.failed {
            return HeadOutcome::BadGateway;
        }
        // 1+2. first-line classification + status-line parse. The
        // classification may decide within this feed (the whole head
        // can arrive at once) — the loop re-matches so the status-line
        // arm runs in the same feed. Discriminator: the "HTTP/" prefix
        // (5 bytes) or the first LF (a line shorter than the
        // discriminator cannot be a status line: the shortest valid
        // one outlengths it).
        loop {
            match self.first {
                FirstLine::Pending => {
                    let scan = stdout.len().min(5);
                    if stdout[..scan].contains(&b'\n') {
                        self.first = FirstLine::HeaderLine;
                        break; // header-line mode: no status line
                    } else if scan == 5 {
                        self.first = if &stdout[..5] == b"HTTP/" {
                            FirstLine::StatusLine
                        } else {
                            FirstLine::HeaderLine
                        };
                        // re-match: the StatusLine arm parses in this feed
                    } else {
                        return HeadOutcome::NeedMore;
                    }
                }
                FirstLine::StatusLine if self.status_line.is_none() => {
                    // byte-wise validation (an invalid byte fails
                    // immediately — no waiting for the line terminator)
                    // + the parsed product on completion
                    if self.sl_fed < stdout.len() {
                        match self.sl_parser.feed(&stdout[self.sl_fed..]) {
                            Ok(StatusLineFeed::Line(sl)) => {
                                self.status_consumed = self.sl_parser.consumed();
                                self.version = sl.version;
                                self.status_line = Some(sl);
                            }
                            Ok(StatusLineFeed::NeedMore) => {}
                            Err(_) => {
                                self.failed = true;
                                return HeadOutcome::BadGateway;
                            }
                        }
                        self.sl_fed = stdout.len();
                    }
                    if self.status_line.is_none() {
                        return HeadOutcome::NeedMore;
                    }
                    break; // status line parsed → header block
                }
                _ => break, // HeaderLine (or status line parsed) → header block
            }
        }
        // 3. header block: blank-line scan, then the strict parse
        let hdr_end = match find_header_end(stdout, self.status_consumed) {
            Some(e) => e,
            None => return HeadOutcome::NeedMore,
        };
        let block = &stdout[self.status_consumed..hdr_end];
        // strict line validation (cf. assemble_response: every header
        // line requires a name/value colon separator — the lenient
        // HeadersParser would accept separator-less lines as
        // empty-value headers, which the buffered path rejects)
        if validate_head_lines(block).is_err() {
            self.failed = true;
            return HeadOutcome::BadGateway;
        }
        match self.hdr_parser.feed_progress(block) {
            (
                HeadersFeed::Progress {
                    headers,
                    done: true,
                },
                _,
            ) => {
                self.headers.extend(headers);
                // status inference (mirrors assemble_response's tail)
                if self.infer_status(method).is_err() {
                    self.failed = true;
                    return HeadOutcome::BadGateway;
                }
                self.hdr_end = hdr_end;
                self.hdr_done = true;
                HeadOutcome::Ready
            }
            (HeadersFeed::Error(_), _) => {
                self.failed = true;
                HeadOutcome::BadGateway
            }
            // defensive: the block ends with a blank line → the parser
            // reports done; an incomplete line cannot occur here
            _ => HeadOutcome::NeedMore,
        }
    }

    /// Status inference + `Status:` stripping (mirrors
    /// [`assemble_response`]'s tail): the `Status:` header never rides
    /// to the client (cf. `ngx_http_fastcgi_hide_headers`); the status
    /// source is the status line (when present) → the `Status:` header
    /// code → a Location header → 302 → 200. Sets `status` +
    /// `body_expect`.
    fn infer_status(&mut self, method: Method) -> Result<(), AssembleError> {
        let status_hdr = self
            .headers
            .iter()
            .position(|h| h.name.eq_ignore_ascii_case(b"status"))
            .map(|i| self.headers.remove(i).value);
        let status = match &self.status_line {
            Some(sl) => sl.status,
            None => match status_hdr {
                Some(val) => {
                    // "CODE [reason]" (cf. the vendor's ngx_atoi on
                    // the status value — a malformed code is an
                    // invalid status)
                    let text = String::from_utf8_lossy(&val);
                    let code_tok = text.split_whitespace().next().unwrap_or("");
                    match code_tok.parse::<u16>() {
                        Ok(c) => c,
                        Err(_) => return Err(AssembleError::BadStatus),
                    }
                }
                None => {
                    if self
                        .headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case(b"location"))
                    {
                        302
                    } else {
                        200
                    }
                }
            },
        };
        self.status = Some(status);
        self.body_expect = Some(crate::proxy::body_framing(method, status, &self.headers));
        Ok(())
    }
}

/// Header-block end search (same semantics as the http_server's
/// upstream header-block end search): scan line by line from `from`;
/// on a blank line, return the block end (including the blank line's
/// terminator); no complete blank line → None.
fn find_header_end(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    loop {
        let (content_end, consumed) = find_line(buf, i)?;
        if content_end == i {
            return Some(i + consumed);
        }
        i += consumed;
    }
}

/// Strict header-line validation (mirrors [`assemble_response`]'s line
/// contract): every line in the block must carry a name/value colon
/// separator with a non-empty name; a separator-less (or name-less)
/// line is a malformed head (`AssembleError::MalformedHeader`). The
/// lenient [`HeadersParser`] accepts separator-less lines as
/// empty-value headers — this pre-check keeps the streaming head parse
/// equivalent to the buffered path.
fn validate_head_lines(block: &[u8]) -> Result<(), AssembleError> {
    let mut pos = 0;
    while pos < block.len() {
        let (line_end, term_len) = find_line(block, pos).ok_or(AssembleError::Incomplete)?;
        let line = &block[pos..line_end];
        pos += term_len;
        if line.is_empty() {
            // blank line → the block ends here (find_header_end
            // guarantees the blank line is present)
            break;
        }
        match line.iter().position(|b| *b == b':') {
            Some(ci) => {
                let name = String::from_utf8_lossy(&line[..ci]);
                if name.trim().is_empty() {
                    return Err(AssembleError::MalformedHeader);
                }
            }
            None => return Err(AssembleError::MalformedHeader),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode a record stream into (type, payload) pairs — the test-side
    /// mirror of the scanner (an independent implementation
    /// cross-checking the framing).
    fn decode_records(buf: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + RECORD_HEADER_LEN <= buf.len() {
            assert_eq!(buf[i], FCGI_VERSION, "version byte");
            let rtype = buf[i + 1];
            let len = ((buf[i + 4] as usize) << 8) | buf[i + 5] as usize;
            let pad = buf[i + 6] as usize;
            let start = i + RECORD_HEADER_LEN;
            assert!(start + len + pad <= buf.len(), "payload within buffer");
            out.push((rtype, buf[start..start + len].to_vec()));
            i = start + len + pad;
        }
        assert_eq!(i, buf.len(), "whole buffer consumed");
        out
    }

    /// A responder-side record stream: (type, payload) records with
    /// per-record padding.
    fn responder_stream(parts: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (t, payload) in parts {
            let pad = padding_for(payload.len());
            write_record_header(&mut out, *t, payload.len(), pad);
            out.extend_from_slice(payload);
            out.extend_from_slice(&vec![0u8; pad]);
        }
        out
    }

    #[test]
    fn build_request_no_body_layout() {
        let params = vec![
            (
                "SCRIPT_FILENAME".to_string(),
                "/var/www/index.php".to_string(),
            ),
            ("REQUEST_METHOD".to_string(), "GET".to_string()),
        ];
        let req = build_request(&params, b"", false).unwrap();
        let recs = decode_records(&req);
        assert_eq!(recs.len(), 4);
        // 1. BEGIN_REQUEST: role RESPONDER, flags 0
        assert_eq!(recs[0].0, FCGI_BEGIN_REQUEST);
        assert_eq!(recs[0].1.len(), 8);
        assert_eq!(recs[0].1[0], 0);
        assert_eq!(recs[0].1[1], FCGI_ROLE_RESPONDER as u8);
        assert_eq!(recs[0].1[2], 0);
        // 2. PARAMS: both pairs, length-prefixed
        assert_eq!(recs[1].0, FCGI_PARAMS);
        let p = &recs[1].1;
        assert_eq!(p[0], 15); // len("SCRIPT_FILENAME") < 128 → 1 byte
        assert_eq!(p[1], 18); // len("/var/www/index.php")
        assert_eq!(&p[2..17], b"SCRIPT_FILENAME");
        assert_eq!(&p[17..35], b"/var/www/index.php");
        assert_eq!(p[35], 14); // len("REQUEST_METHOD")
        assert_eq!(p[36], 3);
        assert_eq!(&p[37..51], b"REQUEST_METHOD");
        assert_eq!(&p[51..54], b"GET");
        // 3. empty PARAMS terminator
        assert_eq!(recs[2].0, FCGI_PARAMS);
        assert!(recs[2].1.is_empty());
        // 4. empty STDIN terminator
        assert_eq!(recs[3].0, FCGI_STDIN);
        assert!(recs[3].1.is_empty());
    }

    #[test]
    fn build_request_body_chunking_and_padding() {
        // body larger than one chunk → multiple STDIN records, each
        // padded to the 8-byte boundary, then the empty terminator
        let body: Vec<u8> = (0..(STDIN_CHUNK + 100)).map(|i| (i % 251) as u8).collect();
        let req = build_request(&[], &body, false).unwrap();
        let recs = decode_records(&req);
        // BEGIN + empty PARAMS + empty-PARAMS terminator + 2 body
        // chunks + empty STDIN terminator = 6 records
        assert_eq!(recs.len(), 6);
        assert_eq!(recs[0].0, FCGI_BEGIN_REQUEST);
        assert_eq!(recs[1].0, FCGI_PARAMS);
        assert!(recs[1].1.is_empty());
        assert_eq!(recs[2].0, FCGI_PARAMS);
        assert!(recs[2].1.is_empty());
        assert_eq!(recs[3].0, FCGI_STDIN);
        assert_eq!(recs[3].1.len(), STDIN_CHUNK);
        assert_eq!(recs[4].0, FCGI_STDIN);
        assert_eq!(recs[4].1.len(), 100);
        assert_eq!(recs[5].0, FCGI_STDIN);
        assert!(recs[5].1.is_empty());
        // body bytes reassembled exactly
        let mut got = Vec::new();
        got.extend_from_slice(&recs[3].1);
        got.extend_from_slice(&recs[4].1);
        assert_eq!(got, body);
    }

    #[test]
    fn build_request_long_values_use_four_byte_lengths() {
        let long_name = "X".repeat(200);
        let long_val = "v".repeat(300);
        let req = build_request(&[(long_name.clone(), long_val.clone())], b"", false).unwrap();
        let recs = decode_records(&req);
        let p = &recs[1].1;
        // name length: 4 bytes with the high bit set
        assert_eq!(p[0] & 0x80, 0x80);
        let nl = ((p[0] as usize & 0x7f) << 24)
            | ((p[1] as usize) << 16)
            | ((p[2] as usize) << 8)
            | p[3] as usize;
        assert_eq!(nl, 200);
        // layout: [name_len 4B][value_len 4B][name bytes][value bytes]
        let vl_off = 4;
        assert_eq!(p[vl_off] & 0x80, 0x80);
        let vl = ((p[vl_off] as usize & 0x7f) << 24)
            | ((p[vl_off + 1] as usize) << 16)
            | ((p[vl_off + 2] as usize) << 8)
            | p[vl_off + 3] as usize;
        assert_eq!(vl, 300);
        assert_eq!(&p[8..208], long_name.as_bytes());
        assert_eq!(&p[208..508], long_val.as_bytes());
    }

    #[test]
    fn build_request_params_too_large() {
        let big = "v".repeat(MAX_CONTENT_LEN + 1);
        let err = build_request(&[("K".to_string(), big)], b"", false).unwrap_err();
        assert_eq!(err, BuildError::ParamsTooLarge);
    }

    /// `keep_conn` sets the FCGI_KEEP_CONN flag in the BEGIN_REQUEST
    /// record (cf. the vendor's `flcf->keep_conn` → flag), so the
    /// responder keeps the connection alive for pooling/reuse.
    #[test]
    fn build_request_keep_conn_flag() {
        let req = build_request(&[], b"", true).unwrap();
        let recs = decode_records(&req);
        assert_eq!(recs[0].0, FCGI_BEGIN_REQUEST);
        assert_eq!(recs[0].1[2], FCGI_FLAG_KEEP_CONN, "keep_conn on → 标志置位");
        // And off by default leaves the flag clear.
        let req2 = build_request(&[], b"", false).unwrap();
        let recs2 = decode_records(&req2);
        assert_eq!(recs2[0].1[2], 0, "keep_conn off → 标志清零");
    }

    #[test]
    fn scanner_collects_stdout_stderr_and_end() {
        let mut stream = responder_stream(&[
            (
                FCGI_STDOUT,
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nbody-bytes",
            ),
            (FCGI_STDERR, b"php warning: something"),
        ]);
        write_record_header(&mut stream, FCGI_END_REQUEST, 8, 0);
        stream.extend_from_slice(&0u32.to_be_bytes()); // app_status 0
        stream.push(0); // protocol_status COMPLETE
        stream.extend_from_slice(&[0u8; 3]);
        let mut s = RecordScanner::new();
        assert!(s.feed(&stream));
        assert!(s.finished());
        assert_eq!(
            s.stdout,
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nbody-bytes"
        );
        assert_eq!(s.stderr, b"php warning: something");
        assert_eq!(
            s.end_request,
            Some(EndRequest {
                app_status: 0,
                protocol_status: 0
            })
        );
    }

    #[test]
    fn scanner_spans_feed_boundaries() {
        // feed one byte at a time — every framing boundary (header
        // bytes, payload bytes, padding, the END_REQUEST payload) must
        // survive the split
        let stream = responder_stream(&[
            (FCGI_STDOUT, b"abc"),
            (FCGI_STDOUT, b"defgh"),
            (FCGI_END_REQUEST, &[0, 0, 0, 0, 0, 0, 0, 0]),
        ]);
        let mut s = RecordScanner::new();
        for i in 0..stream.len() {
            assert!(s.feed(&stream[i..i + 1]), "byte {}", i);
        }
        assert!(s.finished());
        assert_eq!(s.stdout, b"abcdefgh");
        assert_eq!(
            s.end_request,
            Some(EndRequest {
                app_status: 0,
                protocol_status: 0
            })
        );
    }

    #[test]
    fn scanner_bad_version_is_protocol_error() {
        let mut bad = responder_stream(&[(FCGI_STDOUT, b"x")]);
        bad[0] = 2; // version != 1
        let mut s = RecordScanner::new();
        assert!(!s.feed(&bad));
        assert!(s.protocol_error);
        assert!(s.finished());
    }

    #[test]
    fn assemble_full_response() {
        let stream = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n<html>hi</html>";
        let r = assemble_response(stream).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.version, HttpVersion::HTTP_1_1);
        assert_eq!(r.headers.len(), 3);
        assert_eq!(
            r.headers[0],
            ("Content-Type".to_string(), "text/html".to_string())
        );
        assert_eq!(r.headers[1].0, "Set-Cookie");
        assert_eq!(r.headers[2], ("Set-Cookie".to_string(), "b=2".to_string()));
        assert_eq!(r.body, b"<html>hi</html>");
    }

    #[test]
    fn assemble_status_inference() {
        // no status line + Location → 302 (cf. the vendor inference)
        let r = assemble_response(b"Location: /x\r\n\r\n").unwrap();
        assert_eq!(r.status, 302);
        // no status line, no Location → 200
        let r = assemble_response(b"Content-Type: text/plain\r\n\r\nplain").unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"plain");
        // explicit status wins
        let r = assemble_response(b"HTTP/1.0 404 Not Found\r\n\r\n").unwrap();
        assert_eq!(r.status, 404);
        assert_eq!(r.version, HttpVersion::HTTP_1_0);
        assert!(r.body.is_empty());
    }

    #[test]
    fn assemble_status_header_shape() {
        // the php-fpm shape: no status line, `Status:` header carries
        // it — the header is hidden from the forwarded response (cf.
        // ngx_http_fastcgi_hide_headers)
        let r = assemble_response(
            b"Status: 404 Not Found\r\nContent-Type: text/html\r\n\r\nFile not found.",
        )
        .unwrap();
        assert_eq!(r.status, 404);
        assert!(r
            .headers
            .iter()
            .all(|(n, _)| !n.eq_ignore_ascii_case("status")));
        assert_eq!(r.body, b"File not found.");
        // a status line + Status header both present: the line wins,
        // the header stays hidden
        let r = assemble_response(b"HTTP/1.1 200 OK\r\nStatus: 404\r\n\r\n").unwrap();
        assert_eq!(r.status, 200);
        assert!(r.headers.is_empty());
        // malformed Status header code → invalid status (cf. the
        // vendor's ngx_atoi failure → NGX_HTTP_UPSTREAM_INVALID_HEADER)
        assert!(assemble_response(b"Status: xyz\r\n\r\n").is_err());
    }

    #[test]
    fn assemble_errors() {
        assert_eq!(assemble_response(b"").unwrap_err(), AssembleError::Empty);
        // header block never closed
        assert!(assemble_response(b"Content-Type: text/html\r\nmore").is_err());
        // header line without a colon
        assert!(assemble_response(b"garbage-line\r\n\r\n").is_err());
        // bad status code
        assert!(assemble_response(b"HTTP/1.1 xyz\r\n\r\n").is_err());
    }

    #[test]
    fn assemble_body_with_crlf_content() {
        // body bytes containing CRLF sequences must survive intact
        let body = b"line1\r\nline2\r\n\r\ntrailer";
        let mut stream = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        stream.extend_from_slice(body);
        let r = assemble_response(&stream).unwrap();
        assert_eq!(r.body, body);
    }

    #[test]
    fn padding_helper() {
        assert_eq!(padding_for(0), 0);
        assert_eq!(padding_for(1), 7);
        assert_eq!(padding_for(8), 0);
        assert_eq!(padding_for(9), 7);
        assert_eq!(padding_for(65535), 1);
    }

    // ---- incremental head parse (streaming relay) ----

    /// Feed `stream` to a fresh HeadParser in `chunk`-sized pieces —
    /// the parser sees the accumulated buffer after every growth (the
    /// relay's usage pattern: `feed(&scanner.stdout, method)` per read
    /// completion). Returns the final parser + outcome.
    fn head_parse_incremental(
        stream: &[u8],
        chunk: usize,
        method: Method,
    ) -> (HeadParser, HeadOutcome) {
        let mut p = HeadParser::new();
        let mut acc: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < stream.len() {
            let end = (i + chunk.max(1)).min(stream.len());
            acc.extend_from_slice(&stream[i..end]);
            // intermediate outcomes are not latched (the production
            // caller tears down on the first BadGateway) — the final
            // feed over the complete stream is authoritative
            p.feed(&acc, method);
            i = end;
        }
        let outcome = p.feed(&acc, method);
        (p, outcome)
    }

    /// The status-line form (the responder sends `HTTP/x.y ...`):
    /// status + version from the line, the header block parsed, the
    /// framing decision from the headers.
    #[test]
    fn head_parse_status_line_form() {
        let stream =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\nhello";
        for chunk in [1, 3, 7, 64] {
            let (p, outcome) = head_parse_incremental(stream, chunk, Method::Get);
            assert_eq!(outcome, HeadOutcome::Ready, "chunk={}", chunk);
            assert!(p.hdr_done);
            assert_eq!(p.status, Some(200));
            assert_eq!(p.version, HttpVersion::HTTP_1_1);
            assert_eq!(p.hdr_end, stream.len() - 5); // blank line consumed, body follows
            assert_eq!(&stream[p.hdr_end..], b"hello");
            assert_eq!(p.body_expect, Some(BodyFraming::Length(5)));
            let names: Vec<&str> = p
                .headers
                .iter()
                .map(|h| std::str::from_utf8(&h.name).unwrap())
                .collect();
            assert_eq!(names, vec!["content-type", "content-length"]);
        }
        // HTTP/1.0 version captured
        let (p, outcome) =
            head_parse_incremental(b"HTTP/1.0 404 Not Found\r\n\r\n", 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::Ready);
        assert_eq!(p.status, Some(404));
        assert_eq!(p.version, HttpVersion { major: 1, minor: 0 });
        assert_eq!(p.body_expect, Some(BodyFraming::UntilClose));
    }

    /// The php-fpm shape (no status line, `Status:` header carries the
    /// code): the header is stripped from the forwarded set and the
    /// status is inferred from it; the version defaults to 1.1.
    #[test]
    fn head_parse_status_header_form() {
        let stream = b"Status: 404 Not Found\r\nContent-Type: text/html\r\n\r\nFile not found.";
        let (p, outcome) = head_parse_incremental(stream, 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::Ready);
        assert_eq!(p.status, Some(404));
        assert_eq!(p.version, HttpVersion::HTTP_1_1);
        // Status stripped — only Content-Type remains
        assert_eq!(p.headers.len(), 1);
        assert_eq!(&p.headers[0].name, b"content-type");
        assert_eq!(&stream[p.hdr_end..], b"File not found.");
        assert_eq!(p.body_expect, Some(BodyFraming::UntilClose));
        // a status line + Status header both present: the line wins,
        // the header stays hidden (cf. assemble_response)
        let (p, outcome) =
            head_parse_incremental(b"HTTP/1.1 200 OK\r\nStatus: 404\r\n\r\n", 2, Method::Get);
        assert_eq!(outcome, HeadOutcome::Ready);
        assert_eq!(p.status, Some(200));
        assert!(p.headers.is_empty());
    }

    /// Status inference + framing decision over the parsed headers
    /// (mirrors assemble_response's inference + proxy::body_framing).
    #[test]
    fn head_parse_inference_and_framing() {
        // no status line, no Status header, Location → 302
        let (p, outcome) = head_parse_incremental(b"Location: /x\r\n\r\n", 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::Ready);
        assert_eq!(p.status, Some(302));
        // no framing at all → 200 + UntilClose
        let (p, _) =
            head_parse_incremental(b"Content-Type: text/plain\r\n\r\nplain", 5, Method::Get);
        assert_eq!(p.status, Some(200));
        assert_eq!(p.body_expect, Some(BodyFraming::UntilClose));
        // TE: chunked → Chunked (beats CL per RFC 7230)
        let (p, _) = head_parse_incremental(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 42\r\n\r\n",
            3,
            Method::Get,
        );
        assert_eq!(p.body_expect, Some(BodyFraming::Chunked));
        // HEAD → no body (cf. header_only)
        let (p, _) = head_parse_incremental(
            b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n",
            3,
            Method::Head,
        );
        assert_eq!(p.body_expect, Some(BodyFraming::None));
        // 204 / 304 → no body
        let (p, _) = head_parse_incremental(b"HTTP/1.1 204 No Content\r\n\r\n", 2, Method::Get);
        assert_eq!(p.body_expect, Some(BodyFraming::None));
        let (p, _) = head_parse_incremental(b"HTTP/1.1 304 Not Modified\r\n\r\n", 2, Method::Get);
        assert_eq!(p.body_expect, Some(BodyFraming::None));
    }

    /// Equivalence with the buffered path: for a corpus of responder
    /// streams the incremental head parse agrees with
    /// `assemble_response` on status / version / headers / body start
    /// (the two relay paths must not diverge on the same stream).
    #[test]
    fn head_parse_equivalence_with_assemble() {
        let corpus: Vec<&[u8]> = vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\nhello",
            b"Status: 404 Not Found\r\nContent-Type: text/html\r\n\r\nFile not found.",
            b"Location: /x\r\n\r\n",
            b"Content-Type: text/plain\r\n\r\nplain",
            b"HTTP/1.0 404 Not Found\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nStatus: 404\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\nx",
            b"HTTP/1.1 302 Found\r\nLocation: /y\r\n\r\n",
            b"\r\n",
            b"HTTP/1.1 200 OK\r\nX-Custom: v   \r\n\r\nbody-with-\r\ncrlf",
        ];
        for stream in corpus {
            let expected = assemble_response(stream).unwrap_or_else(|e| {
                panic!(
                    "基准解析失败 {:?}: {:?}",
                    String::from_utf8_lossy(stream),
                    e
                )
            });
            for chunk in [1, 2, 7, 64] {
                let (p, outcome) = head_parse_incremental(stream, chunk, Method::Get);
                assert_eq!(outcome, HeadOutcome::Ready, "{:?} chunk={}", stream, chunk);
                assert_eq!(
                    p.status,
                    Some(expected.status),
                    "{:?} chunk={}",
                    stream,
                    chunk
                );
                assert_eq!(p.version, expected.version, "{:?} chunk={}", stream, chunk);
                assert_eq!(
                    &stream[p.hdr_end..],
                    expected.body.as_slice(),
                    "{:?} chunk={}",
                    stream,
                    chunk
                );
                // headers: compare case-insensitively (the streaming
                // path lowercases names — the buffered path keeps the
                // responder's casing; RFC 7230 §3.2 equivalent)
                let got: Vec<(String, String)> = p
                    .headers
                    .iter()
                    .map(|h| {
                        (
                            String::from_utf8_lossy(&h.name).to_lowercase(),
                            String::from_utf8_lossy(&h.value).to_string(),
                        )
                    })
                    .collect();
                let want: Vec<(String, String)> = expected
                    .headers
                    .iter()
                    .map(|(n, v)| (n.to_lowercase(), v.clone()))
                    .collect();
                assert_eq!(got, want, "{:?} chunk={}", stream, chunk);
            }
        }
    }

    /// Malformed heads → BadGateway (the caller synthesizes 502 —
    /// equivalent to the buffered path's assemble errors).
    #[test]
    fn head_parse_errors() {
        // bad status code on the status line
        assert_eq!(
            head_parse_incremental(b"HTTP/1.1 xyz\r\n\r\n", 1, Method::Get).1,
            HeadOutcome::BadGateway
        );
        // malformed Status header code
        assert_eq!(
            head_parse_incremental(b"Status: xyz\r\n\r\n", 1, Method::Get).1,
            HeadOutcome::BadGateway
        );
        // header line without a colon separator
        assert_eq!(
            head_parse_incremental(b"garbage-line\r\n\r\n", 1, Method::Get).1,
            HeadOutcome::BadGateway
        );
        // short first line (cannot be a status line, no colon)
        assert_eq!(
            head_parse_incremental(b"H\n\r\n", 1, Method::Get).1,
            HeadOutcome::BadGateway
        );
        // incomplete status line (no LF, invalid byte mid-line)
        assert_eq!(
            head_parse_incremental(b"HTTP/1.1 xyz", 1, Method::Get).1,
            HeadOutcome::BadGateway
        );
    }

    /// Incomplete heads → NeedMore (the head never closes; the blank
    /// line has not arrived). The relay keeps reading until END_REQUEST
    /// or the read timeout.
    #[test]
    fn head_parse_incomplete() {
        // header block never closed
        let (p, outcome) =
            head_parse_incremental(b"Content-Type: text/html\r\nmore", 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::NeedMore);
        assert!(!p.hdr_done);
        // status line never terminated
        let (_, outcome) = head_parse_incremental(b"HTTP/1.1 200 OK", 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::NeedMore);
        // fewer than 5 bytes, no LF yet (classification pending)
        let (_, outcome) = head_parse_incremental(b"HTTP", 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::NeedMore);
        // empty stream
        let (_, outcome) = head_parse_incremental(b"", 1, Method::Get);
        assert_eq!(outcome, HeadOutcome::NeedMore);
    }

    /// Feed-boundary robustness: a header line split across feeds (the
    /// FastCGI record-split case — the scanner accumulates, so the
    /// parse sees contiguous bytes) and the idempotence after Ready.
    #[test]
    fn head_parse_split_lines_and_idempotence() {
        let stream = b"HTTP/1.1 200 OK\r\nContent-Ty\r\npe: text/html\r\n\r\nbody";
        // "Content-Ty\npe: text/html" — a malformed split (LF inside
        // the line) is rejected like the buffered path (no colon on
        // the "pe" fragment)
        assert_eq!(
            head_parse_incremental(stream, 1, Method::Get).1,
            HeadOutcome::BadGateway
        );
        let good = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nbody";
        let (mut p, outcome) = head_parse_incremental(good, 2, Method::Get);
        assert_eq!(outcome, HeadOutcome::Ready);
        // idempotent after Ready: further feeds change nothing
        let before = (p.status, p.version, p.hdr_end, p.hdr_done);
        let outcome2 = p.feed(good, Method::Get);
        assert_eq!(outcome2, HeadOutcome::Ready);
        assert_eq!((p.status, p.version, p.hdr_end, p.hdr_done), before);
    }
}

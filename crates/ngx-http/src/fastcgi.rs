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
//! The io_uring upstream pipeline driving these pieces lives in
//! `http_server` (decision/execution separation, cf. the proxy module).

use crate::parse::HttpVersion;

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
}

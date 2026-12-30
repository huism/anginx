//! HTTP/2 frame codec (subset of nginx `src/http/v2/ngx_http_v2.c`
//! frame handling; RFC 7540 §4.1 frame format).
//!
//! Frame header, 9 bytes: length(24) | type(8) | flags(8) | R(1) |
//! stream-id(31).

/// The h2 connection preface (mirrors ngx_http_v2's preface check;
/// RFC 7540 §3.5).
pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Frame header length in bytes.
pub const FRAME_HEADER_LEN: usize = 9;

/// Frame types (mirrors `ngx_http_v2_frame_types`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Data = 0x0,
    Headers = 0x1,
    Priority = 0x2,
    RstStream = 0x3,
    Settings = 0x4,
    PushPromise = 0x5,
    Ping = 0x6,
    GoAway = 0x7,
    WindowUpdate = 0x8,
    Continuation = 0x9,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Option<FrameType> {
        Some(match v {
            0x0 => FrameType::Data,
            0x1 => FrameType::Headers,
            0x2 => FrameType::Priority,
            0x3 => FrameType::RstStream,
            0x4 => FrameType::Settings,
            0x5 => FrameType::PushPromise,
            0x6 => FrameType::Ping,
            0x7 => FrameType::GoAway,
            0x8 => FrameType::WindowUpdate,
            0x9 => FrameType::Continuation,
            _ => return None,
        })
    }
}

/// Frame flag bits (RFC 7540 §4).
pub mod flags {
    pub const END_STREAM: u8 = 0x1;
    pub const END_HEADERS: u8 = 0x4;
    pub const ACK: u8 = 0x1;
    pub const PADDING: u8 = 0x8;
    pub const PRIORITY: u8 = 0x20;
}

/// SETTINGS identifiers (mirrors `ngx_http_v2_settings`).
pub mod setting {
    pub const HEADER_TABLE_SIZE: u16 = 0x1;
    pub const ENABLE_PUSH: u16 = 0x2;
    pub const MAX_CONCURRENT_STREAMS: u16 = 0x3;
    pub const INITIAL_WINDOW_SIZE: u16 = 0x4;
    pub const MAX_FRAME_SIZE: u16 = 0x5;
}

/// A parsed frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub stream_id: u32,
    pub kind: FrameType,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn has_end_stream(&self) -> bool {
        self.flags & flags::END_STREAM != 0
    }
    pub fn has_end_headers(&self) -> bool {
        self.flags & flags::END_HEADERS != 0
    }
}

/// Frame parsing error (mirrors the CONNECTION_ERROR /
/// FRAME_SIZE_ERROR paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Unknown frame type (mirrors `NGHTTP2_FRAME_TYPE` →
    /// connection error)
    UnknownType,
    /// Length exceeds the limit (mirrors the default
    /// `max_frame_size` of 65535)
    TooLarge,
}

/// Parse one frame from a buffer. If the buffer holds less than a
/// full frame, returns `Ok(None)` (the caller waits for more data).
///
/// ```
/// use ngx_http::h2::frame::{parse_frame, FrameType, FRAME_HEADER_LEN};
///
/// // A zero-length DATA frame on stream 0.
/// let mut buf = Vec::new();
/// buf.extend_from_slice(&0u32.to_be_bytes()[1..]); // length = 0
/// buf.push(FrameType::Data as u8);
/// buf.push(0); // flags
/// buf.extend_from_slice(&0u32.to_be_bytes()); // stream id 0
/// assert_eq!(buf.len(), FRAME_HEADER_LEN);
///
/// let frame = parse_frame(&buf).unwrap().unwrap();
/// assert_eq!(frame.kind, FrameType::Data);
/// assert!(frame.payload.is_empty());
/// ```
pub fn parse_frame(buf: &[u8]) -> Result<Option<Frame>, FrameError> {
    if buf.len() < FRAME_HEADER_LEN {
        return Ok(None);
    }
    let length = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
    let kind = FrameType::from_u8(buf[3]).ok_or(FrameError::UnknownType)?;
    let fl = buf[4];
    // Stream Identifier: 32-bit big-endian, the top bit R is reserved.
    // cf. vendor ngx_http_v2.h:333 `parse_sid(p) = parse_uint32(p) & 0x7fffffff`
    // — nginx (consistent with RFC 7540 §4.1 "the recipient ignores reserved bits") masks
    // the R bit rather than erroring. (Fuzz-found bug: it once mis-checked buf[8]'s top bit —
    // legal frames with stream_id ≥ 0x80 wrongly rejected, R-bit frames ≥ 2^31 slipped through.)
    let stream_id = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) & 0x7f_ff_ff_ff;
    if length > 0xffff {
        // within the u24 bound; cf. the max_frame_size check left to the h2 layer (INITIAL default)
        return Err(FrameError::TooLarge);
    }
    if buf.len() < FRAME_HEADER_LEN + length {
        return Ok(None);
    }
    let mut payload = buf[FRAME_HEADER_LEN..FRAME_HEADER_LEN + length].to_vec();
    // PADDING: the first byte is the padding length, stripped
    if fl & flags::PADDING != 0 {
        if payload.is_empty() {
            return Err(FrameError::TooLarge);
        }
        let pad = payload[0] as usize;
        if pad + 1 > payload.len() {
            return Err(FrameError::TooLarge);
        }
        // layout: [pad_len][data][padding×pad] — truncate the trailing padding, then strip the first byte
        let data_end = payload.len() - pad;
        payload.truncate(data_end);
        payload.remove(0);
    }
    // PRIORITY (cf. RFC 7540 §6.2 / ngx_http_v2: a HEADERS frame may
    // carry the P flag with a 5-octet inline priority field —
    // exclusive flag + dependency (31 bits) + weight — ahead of the
    // header block; with both flags the layout is
    // [pad_len][priority][fragment][padding], so after the padding
    // strip the field sits directly before the fragment)
    if fl & flags::PRIORITY != 0 && kind == FrameType::Headers {
        if payload.len() < 5 {
            return Err(FrameError::TooLarge);
        }
        payload.drain(..5);
    }
    Ok(Some(Frame {
        stream_id,
        kind,
        flags: fl,
        payload,
    }))
}

/// Write a frame (no padding; mirrors the frame constructors in
/// ngx_http_v2).
pub fn write_frame(kind: FrameType, fl: u8, stream_id: u32, payload: &[u8], out: &mut Vec<u8>) {
    let len = payload.len();
    out.push((len >> 16) as u8);
    out.push((len >> 8) as u8);
    out.push(len as u8);
    out.push(kind as u8);
    out.push(fl);
    out.extend_from_slice(&stream_id.to_be_bytes()); // R bit = 0 (id < 2^31)
    out.extend_from_slice(payload);
}

/// Parse a SETTINGS frame payload (mirrors
/// `ngx_http_v2_process_settings`).
pub fn parse_settings(payload: &[u8]) -> Vec<(u16, u32)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 6 <= payload.len() {
        let id = u16::from_be_bytes([payload[i], payload[i + 1]]);
        let val = u32::from_be_bytes([
            payload[i + 2],
            payload[i + 3],
            payload[i + 4],
            payload[i + 5],
        ]);
        out.push((id, val));
        i += 6;
    }
    out
}

/// WINDOW_UPDATE payload (increment, u31; RFC 7540 §6.9).
pub fn parse_window_update(payload: &[u8]) -> Option<u32> {
    if payload.len() != 4 {
        return None;
    }
    Some(u32::from_be_bytes([
        payload[0] & 0x7f,
        payload[1],
        payload[2],
        payload[3],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic_frame() {
        // DATA frame on stream 1, payload "hi"
        let mut buf = Vec::new();
        write_frame(FrameType::Data, 0, 1, b"hi", &mut buf);
        assert_eq!(buf.len(), 9 + 2);
        let f = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(f.kind, FrameType::Data);
        assert_eq!(f.stream_id, 1);
        assert_eq!(f.payload, b"hi");
    }

    #[test]
    fn parse_partial_returns_none() {
        let mut buf = Vec::new();
        write_frame(FrameType::Data, 0, 1, b"hello", &mut buf);
        buf.truncate(12); // payload incomplete
        assert!(parse_frame(&buf).unwrap().is_none());
        assert!(parse_frame(&buf[..5]).unwrap().is_none());
    }

    #[test]
    fn parse_unknown_type_error() {
        let buf = vec![0, 0, 0, 0x63, 0, 0, 0, 0, 1]; // type 0x63 unknown
        assert_eq!(parse_frame(&buf), Err(FrameError::UnknownType));
    }

    #[test]
    fn parse_padding_stripped() {
        // DATA + PADDING: payload = [pad_len=2, "a", pad, pad]
        let mut buf = Vec::new();
        write_frame(
            FrameType::Data,
            flags::PADDING,
            1,
            &[2, b'a', 0, 0],
            &mut buf,
        );
        let f = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(f.payload, b"a");
    }

    #[test]
    fn reserved_bit_masked_not_error() {
        // the R bit (the top bit of the Stream Identifier, i.e. the MSB of buf[5]) set:
        // cf. the nginx parse_sid masking rather than erroring (RFC 7540 §4.1 recipient ignores).
        // 0x81000080 & 0x7fffffff = 0x01000080
        let mut buf = vec![0, 0, 0, 0, 0];
        buf.extend_from_slice(&[0x81, 0x00, 0x00, 0x80]);
        let f = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(f.stream_id, 0x0100_0080);

        // the last byte's top bit is no longer an error source (regression guard for the old
        // mis-rejection path): stream_id = 0x81 → parses normally
        let mut buf2 = vec![0, 0, 0, 0, 0];
        buf2.extend_from_slice(&[0x00, 0x00, 0x00, 0x81]);
        let f2 = parse_frame(&buf2).unwrap().unwrap();
        assert_eq!(f2.stream_id, 0x81);
    }

    #[test]
    fn settings_and_window_update_payloads() {
        // build a standard 6-byte entry
        let mut p: Vec<u8> = Vec::new();
        p.extend_from_slice(&setting::HEADER_TABLE_SIZE.to_be_bytes());
        p.extend_from_slice(&4096u32.to_be_bytes());
        p.extend_from_slice(&setting::MAX_CONCURRENT_STREAMS.to_be_bytes());
        p.extend_from_slice(&100u32.to_be_bytes());
        let parsed = parse_settings(&p);
        assert_eq!(
            parsed,
            vec![
                (setting::HEADER_TABLE_SIZE, 4096),
                (setting::MAX_CONCURRENT_STREAMS, 100)
            ]
        );

        let mut w: Vec<u8> = Vec::new();
        w.extend_from_slice(&1024u32.to_be_bytes());
        assert_eq!(parse_window_update(&w), Some(1024));
        // R-bit stripping
        let w2: [u8; 4] = [0x80, 0, 0, 0];
        assert_eq!(parse_window_update(&w2), Some(0));
    }

    #[test]
    fn flags_helpers() {
        let mut buf = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::END_STREAM | flags::END_HEADERS,
            3,
            b"x",
            &mut buf,
        );
        let f = parse_frame(&buf).unwrap().unwrap();
        assert!(f.has_end_stream());
        assert!(f.has_end_headers());
        assert_eq!(f.stream_id, 3);
    }

    #[test]
    fn preface_constant() {
        assert_eq!(PREFACE, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        assert_eq!(PREFACE.len(), 24);
    }

    #[test]
    fn parse_priority_flag_stripped_on_headers() {
        // HEADERS + PRIORITY: a 5-octet inline priority field
        // (dependency 0, weight 201) sits ahead of the header block
        // (cf. the Chrome/Blink inline priority; RFC 7540 §6.2)
        let mut buf = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::PRIORITY | flags::END_HEADERS,
            1,
            &[0x00, 0x00, 0x00, 0x00, 201, 0x82, 0x84],
            &mut buf,
        );
        let f = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(f.payload, vec![0x82, 0x84]);
    }

    #[test]
    fn parse_priority_with_padding_layout() {
        // both flags: [pad_len][priority][fragment][padding]
        let mut payload = vec![3u8]; // pad length
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 16]); // priority: dep 0, weight 16
        payload.extend_from_slice(&[0x82, 0x84]); // fragment
        payload.extend_from_slice(&[0, 0, 0]); // padding ×3
        let mut buf = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::PADDING | flags::PRIORITY | flags::END_HEADERS,
            1,
            &payload,
            &mut buf,
        );
        let f = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(f.payload, vec![0x82, 0x84]);
    }

    #[test]
    fn parse_priority_not_stripped_on_other_frame_types() {
        // the P flag is meaningful on HEADERS only (RFC 7540 §6.2);
        // other frame types keep their payload untouched
        let mut buf = Vec::new();
        write_frame(
            FrameType::Data,
            flags::PRIORITY,
            1,
            &[1, 2, 3, 4, 5, 6],
            &mut buf,
        );
        let f = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(f.payload, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn parse_priority_truncated_payload_errors() {
        // a priority field shorter than 5 octets → frame error
        let mut buf = Vec::new();
        write_frame(FrameType::Headers, flags::PRIORITY, 1, &[0, 0, 0], &mut buf);
        assert!(parse_frame(&buf).is_err());
    }
}

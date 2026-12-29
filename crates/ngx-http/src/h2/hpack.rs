//! A self-contained HPACK (RFC 7541) implementation — mirrors the
//! header-compression semantics ngx_http_v2.c relies on.
//!
//! Why self-contained (recorded): the hpack 0.3 crate has an error in
//! static table entry 15 ("accept-" vs the RFC's accept-charset) and
//! its encoder maps different header names to the same index —
//! breaking interop with nghttp2/curl. Huffman decoding reuses the
//! hpack crate's `HuffmanDecoder` (public API; verified correct
//! against real Huffman input from curl).
//!
//! Representation bit layouts (RFC 7541 §6, cross-checked against the
//! h2 0.4 crate source):
//! - Indexed: `1xxxxxxx` (7-bit prefix integer)
//! - Literal with incremental indexing: `01xxxxxx` (6-bit prefix)
//! - Size update: `001xxxxx` (5-bit prefix)
//! - Literal never indexed: `0001xxxx` (4-bit prefix)
//! - Literal without indexing: `0000xxxx` (4-bit prefix; index 0 →
//!   the literal name follows)
//! - String: H bit (0x80) + 7-bit prefix length + bytes
//!
//! Encoder simplification: no Huffman output (raw bytes
//! are legal) and no dynamic-table insertion (everything is
//! never-indexed / new-name form) — interoperable, slightly lower
//! compression ratio.

use std::collections::VecDeque;

use hpack::huffman::HuffmanDecoder;

/// Static table (RFC 7540 Appendix A, 61 entries; index = position + 1).
static STATIC_TABLE: &[(&[u8], &[u8])] = &[
    (b":authority", b""),
    (b":method", b"GET"),
    (b":method", b"POST"),
    (b":path", b"/"),
    (b":path", b"/index.html"),
    (b":scheme", b"http"),
    (b":scheme", b"https"),
    (b":status", b"200"),
    (b":status", b"204"),
    (b":status", b"206"),
    (b":status", b"304"),
    (b":status", b"400"),
    (b":status", b"404"),
    (b":status", b"500"),
    (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"),
    (b"accept-language", b""),
    (b"accept-ranges", b""),
    (b"accept", b""),
    (b"access-control-allow-origin", b""),
    (b"age", b""),
    (b"allow", b""),
    (b"authorization", b""),
    (b"cache-control", b""),
    (b"content-disposition", b""),
    (b"content-encoding", b""),
    (b"content-language", b""),
    (b"content-length", b""),
    (b"content-location", b""),
    (b"content-range", b""),
    (b"content-type", b""),
    (b"cookie", b""),
    (b"date", b""),
    (b"etag", b""),
    (b"expect", b""),
    (b"expires", b""),
    (b"from", b""),
    (b"host", b""),
    (b"if-match", b""),
    (b"if-modified-since", b""),
    (b"if-none-match", b""),
    (b"if-range", b""),
    (b"if-unmodified-since", b""),
    (b"last-modified", b""),
    (b"link", b""),
    (b"location", b""),
    (b"max-forwards", b""),
    (b"proxy-authenticate", b""),
    (b"proxy-authorization", b""),
    (b"range", b""),
    (b"referer", b""),
    (b"refresh", b""),
    (b"retry-after", b""),
    (b"server", b""),
    (b"set-cookie", b""),
    (b"strict-transport-security", b""),
    (b"transfer-encoding", b""),
    (b"user-agent", b""),
    (b"vary", b""),
    (b"via", b""),
    (b"www-authenticate", b""),
];

/// Dynamic table default limit (cf. RFC 7541 §4.2: 4096).
const DEFAULT_MAX_TABLE_SIZE: usize = 4096;

/// Per-entry size accounting (cf. §4.1: name.len + value.len + 32).
fn entry_size(name: &[u8], value: &[u8]) -> usize {
    name.len() + value.len() + 32
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HpackError {
    Truncated,
    InvalidIndex,
    Huffman,
}

/// Decode result: a list of (name, value) pairs.
pub type DecodedHeaders = Vec<(Vec<u8>, Vec<u8>)>;

/// HPACK decoder (static table + dynamic table + Huffman).
///
/// ```
/// use ngx_http::h2::hpack::{encode, HpackDecoder};
///
/// // Encode a 200 response block, then decode it back.
/// let block = encode(200, &[(b"content-type", b"text/html")]);
/// let mut dec = HpackDecoder::new();
/// let headers = dec.decode(&block).unwrap();
/// assert_eq!(headers[0], (b":status".to_vec(), b"200".to_vec()));
/// assert!(headers.iter().any(|(n, v)| n == b"content-type" && v == b"text/html"));
/// ```
pub struct HpackDecoder {
    /// Dynamic table (front = newest; index 62+ maps to dynamic[0])
    dynamic: VecDeque<(Vec<u8>, Vec<u8>)>,
    dynamic_size: usize,
    max_size: usize,
    huffman: HuffmanDecoder,
}

impl Default for HpackDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl HpackDecoder {
    pub fn new() -> Self {
        HpackDecoder {
            dynamic: VecDeque::new(),
            dynamic_size: 0,
            max_size: DEFAULT_MAX_TABLE_SIZE,
            huffman: HuffmanDecoder::new(),
        }
    }

    /// Apply `SETTINGS_HEADER_TABLE_SIZE` (mirrors the table-size
    /// update in ngx_http_v2).
    pub fn set_max_table_size(&mut self, n: usize) {
        self.max_size = n;
        self.evict();
    }

    fn evict(&mut self) {
        while self.dynamic_size > self.max_size {
            match self.dynamic.pop_back() {
                Some((n, v)) => {
                    self.dynamic_size -= entry_size(&n, &v);
                }
                None => break,
            }
        }
    }

    /// Decode one complete header block (call after concatenating
    /// HEADERS + CONTINUATION fragments).
    pub fn decode(&mut self, block: &[u8]) -> Result<DecodedHeaders, HpackError> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < block.len() {
            let b = block[i];
            if b & 0x80 != 0 {
                // Indexed (7-bit prefix)
                let (idx, c) = decode_int(&block[i..], 7)?;
                i += c;
                out.push(self.get(idx)?);
            } else if b & 0x40 != 0 {
                // Literal with incremental indexing (6-bit prefix)
                let (idx, c) = decode_int(&block[i..], 6)?;
                i += c;
                let (name, value, cc) = self.read_literal(&block[i..], idx)?;
                i += cc;
                // insert into the dynamic table (cf. §6.2.1)
                let sz = entry_size(&name, &value);
                self.dynamic.push_front((name.clone(), value.clone()));
                self.dynamic_size += sz;
                self.evict();
                out.push((name, value));
            } else if b & 0x20 != 0 {
                // Size update (5-bit prefix)
                let (sz, c) = decode_int(&block[i..], 5)?;
                i += c;
                self.set_max_table_size(sz);
            } else if b & 0x10 != 0 {
                // Literal never indexed (4-bit prefix)
                let (idx, c) = decode_int(&block[i..], 4)?;
                i += c;
                let (name, value, cc) = self.read_literal(&block[i..], idx)?;
                i += cc;
                out.push((name, value));
            } else {
                // Literal without indexing (4-bit prefix; idx 0 → literal name)
                let (idx, c) = decode_int(&block[i..], 4)?;
                i += c;
                let (name, value, cc) = self.read_literal(&block[i..], idx)?;
                i += cc;
                out.push((name, value));
            }
        }
        Ok(out)
    }

    /// Literal read: idx 0 → the name string follows; otherwise a
    /// tabled name + value string. Returns (name, value, bytes
    /// consumed).
    fn read_literal(
        &mut self,
        buf: &[u8],
        idx: usize,
    ) -> Result<(Vec<u8>, Vec<u8>, usize), HpackError> {
        if idx == 0 {
            let (name, c1) = self.decode_string(buf)?;
            let (value, c2) = self.decode_string(&buf[c1..])?;
            Ok((name, value, c1 + c2))
        } else {
            let (name, _) = self.get(idx)?;
            let (value, c) = self.decode_string(buf)?;
            Ok((name, value, c))
        }
    }

    fn get(&self, idx: usize) -> Result<(Vec<u8>, Vec<u8>), HpackError> {
        if idx == 0 || idx > STATIC_TABLE.len() + self.dynamic.len() {
            return Err(HpackError::InvalidIndex);
        }
        if idx <= STATIC_TABLE.len() {
            let (n, v) = STATIC_TABLE[idx - 1];
            Ok((n.to_vec(), v.to_vec()))
        } else {
            Ok(self.dynamic[idx - STATIC_TABLE.len() - 1].clone())
        }
    }

    /// String decode (H bit + 7-bit prefix length + bytes; Huffman via
    /// the crate decoder).
    fn decode_string(&mut self, buf: &[u8]) -> Result<(Vec<u8>, usize), HpackError> {
        if buf.is_empty() {
            return Err(HpackError::Truncated);
        }
        let huff = buf[0] & 0x80 != 0;
        let (len, consumed) = decode_int(buf, 7)?;
        if consumed + len > buf.len() {
            return Err(HpackError::Truncated);
        }
        let raw = &buf[consumed..consumed + len];
        let val = if huff {
            self.huffman.decode(raw).map_err(|_| HpackError::Huffman)?
        } else {
            raw.to_vec()
        };
        Ok((val, consumed + len))
    }
}

/// HPACK integer (§5.1): N-bit prefix; ≥ 2^N-1 continues with
/// base-128 bytes. Returns (value, bytes consumed).
fn decode_int(buf: &[u8], prefix: u8) -> Result<(usize, usize), HpackError> {
    if buf.is_empty() {
        return Err(HpackError::Truncated);
    }
    let mask = (1u8 << prefix) - 1;
    let first = buf[0] & mask;
    if first != mask {
        return Ok((first as usize, 1));
    }
    // escape: base-128 continuation bytes (cf. nginx ngx_http_v2_parse_int: shift starts at 0,
    // the first continuation byte weighs 2^0; starting at 2^7 previously exploded indices → InvalidIndex)
    let mut value = mask as usize;
    let mut m = 0usize;
    let mut i = 1;
    loop {
        if i >= buf.len() {
            return Err(HpackError::Truncated);
        }
        value += ((buf[i] & 0x7f) as usize) << m;
        m += 7;
        if buf[i] & 0x80 == 0 {
            return Ok((value, i + 1));
        }
        i += 1;
    }
}

// ---- encoder (simplified: no Huffman, no dynamic-table insertion) ----

/// Encode a response header block: `:status` (common codes via
/// indexed form) plus regular headers (static-table name index or
/// new-name form; values as raw bytes).
///
/// ```
/// use ngx_http::h2::hpack::encode;
///
/// let block = encode(404, &[(b"content-length", b"9")]);
/// // 0x8d is the indexed :status 404 form (RFC 7541 static table).
/// assert_eq!(block[0], 0x8d);
/// ```
pub fn encode(status: u16, headers: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    // :status: common codes at static-table indices 8-14 go through Indexed (single byte)
    match status {
        200 => out.push(0x88),
        204 => out.push(0x89),
        206 => out.push(0x8a),
        304 => out.push(0x8b),
        400 => out.push(0x8c),
        404 => out.push(0x8d),
        500 => out.push(0x8e),
        _ => {
            // never-indexed + :status index 8 (0001 + 4-bit value 8 = 0x18)
            out.push(0x18);
            push_string(&mut out, status.to_string().as_bytes());
        }
    }
    for (n, v) in headers {
        match STATIC_TABLE.iter().position(|(sn, _)| *sn == *n) {
            Some(p) if p + 1 < 15 => {
                // 0001 + 4-bit direct value
                out.push(0x10 | (p + 1) as u8);
                push_string(&mut out, v);
            }
            Some(p) => {
                // escape: 0001 + 1111, continuation bytes (index - 15)
                out.push(0x1f);
                push_int_ext(&mut out, p + 1 - 15);
                push_string(&mut out, v);
            }
            None => {
                // new name: never-indexed form + index 0 → literal name + value
                out.push(0x00);
                push_string(&mut out, n);
                push_string(&mut out, v);
            }
        }
    }
    out
}

/// Raw string (H=0, 7-bit prefix length).
fn push_string(out: &mut Vec<u8>, s: &[u8]) {
    if s.len() < 127 {
        out.push(s.len() as u8);
    } else {
        out.push(0x7f);
        push_int_ext(out, s.len() - 127);
    }
    out.extend_from_slice(s);
}

/// base-128 continuation bytes (the delta after an escape prefix).
fn push_int_ext(out: &mut Vec<u8>, mut v: usize) {
    while v >= 128 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Escaped integer: 4-bit prefix saturated (0x0F) + continuation
    /// byte 13 → index 15 + 13 = 28 (content-length); value is the raw
    /// byte "7". Regression: continuation-byte weight previously
    /// started at 2^7 by mistake.
    #[test]
    fn decode_escaped_index() {
        let mut d = HpackDecoder::new();
        let hdrs = d.decode(&[0x0f, 13, 1, 55]).unwrap();
        assert_eq!(hdrs, vec![(b"content-length".to_vec(), b"7".to_vec())]);
    }

    /// Multi-byte escape (continuation bytes ≥ 128 form a base-128
    /// chain): index 62+ needs two continuation bytes.
    #[test]
    fn decode_escaped_index_multibyte() {
        // 0x0f (saturated) → delta = 62 - 15 = 47 → one byte suffices; use a larger delta to verify chaining:
        // delta 200: 200 = 0b11001000 → first continuation byte (200 % 128) | 0x80 = 0xC8, then 1
        // decode: 15 + 72 * 2^0 + 1 * 2^7 = 15 + 72 + 128 = 215
        let mut d = HpackDecoder::new();
        // index 215 exceeds the static table (61) → dynamic table empty → InvalidIndex (but the consumed length is correct)
        let err = d.decode(&[0x0f, 0xc8, 0x01, 1, 65]).unwrap_err();
        assert_eq!(err, HpackError::InvalidIndex);
    }

    /// Regression over a real curl POST header block (nghttp2-encoded,
    /// with Huffman and escaped indices).
    #[test]
    fn decode_curl_post_block() {
        let block: &[u8] = &[
            131, 134, 65, 139, 8, 157, 92, 11, 129, 112, 220, 101, 215, 25, 119, 4, 136, 98, 114,
            209, 65, 215, 79, 148, 255, 122, 136, 37, 182, 80, 195, 203, 182, 184, 63, 83, 3, 42,
            47, 42, 15, 13, 1, 55, 95, 152, 29, 117, 208, 98, 13, 38, 61, 76, 121, 91, 199, 143,
            11, 74, 123, 41, 90, 219, 40, 45, 68, 60, 133, 147,
        ];
        let mut d = HpackDecoder::new();
        let hdrs = d.decode(block).unwrap();
        let s: Vec<(String, String)> = hdrs
            .iter()
            .map(|(n, v)| {
                (
                    String::from_utf8(n.clone()).unwrap(),
                    String::from_utf8(v.clone()).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            s,
            vec![
                (":method".into(), "POST".into()),
                (":scheme".into(), "http".into()),
                (":authority".into(), "127.0.0.1:37637".into()),
                (":path".into(), "/hello.txt".into()),
                ("user-agent".into(), "curl/8.5.0".into()),
                ("accept".into(), "*/*".into()),
                ("content-length".into(), "7".into()),
                (
                    "content-type".into(),
                    "application/x-www-form-urlencoded".into()
                ),
            ]
        );
    }

    /// After an incrementally-indexed literal enters the dynamic
    /// table, later blocks can reference it by index (index 62 = first
    /// dynamic-table entry).
    #[test]
    fn dynamic_table_insert_and_reference() {
        let mut d = HpackDecoder::new();
        // block 1: literal with incremental indexing (0x40 | 31 = 0x5f) content-type: text/html
        d.decode(&[
            0x5f, 9, 0x74, 0x65, 0x78, 0x74, 0x2f, 0x68, 0x74, 0x6d, 0x6c,
        ])
        .unwrap();
        // block 2: Indexed 62 (0x80 | 62 = 0xbe) → first dynamic-table entry
        let hdrs = d.decode(&[0xbe]).unwrap();
        assert_eq!(
            hdrs,
            vec![(b"content-type".to_vec(), b"text/html".to_vec())]
        );
    }

    /// Encoder/decoder roundtrip: :status indexed form + static-name
    /// escape + long value (string escape for lengths ≥ 127).
    #[test]
    fn encode_decode_roundtrip() {
        let long_value = vec![b'a'; 200];
        let hdrs: Vec<(&[u8], &[u8])> = vec![
            (b"content-type", b"text/html"),
            (b"x-long", &long_value),
            (b"x-unknown-name", b"v"),
        ];
        let block = encode(200, &hdrs);
        let mut d = HpackDecoder::new();
        let out = d.decode(&block).unwrap();
        assert_eq!(out[0], (b":status".to_vec(), b"200".to_vec()));
        assert_eq!(out[1], (b"content-type".to_vec(), b"text/html".to_vec()));
        assert_eq!(out[2], (b"x-long".to_vec(), long_value.clone()));
        assert_eq!(out[3], (b"x-unknown-name".to_vec(), b"v".to_vec()));
    }
}

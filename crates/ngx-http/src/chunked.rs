//! # Chunked transfer coding (RFC 7230 §4.1)
//!
//! Mirrors nginx's upstream chunked response handling — when the
//! proxy receives an upstream response with
//! `Transfer-Encoding: chunked`, it decodes it into a plain body.
//!
//! # M5 scope
//!
//! - Decoding (upstream responses): this module; format
//!   `chunk = size [chunk-ext] CRLF data CRLF`, terminated by
//!   `0 CRLF` + trailer section (trailer content ignored) + final
//!   CRLF (per the RFC 7230 chunked-body structure)
//! - Encoding (chunked sending): served by the streaming response
//!   path (M5 follow-up)
//! - Fully-buffered decoding (M5.1) + streaming incremental decoding
//!   ([`ChunkDecoder`] — the chunked upstream path of streamed proxy
//!   relay)
//! - Malformed chunked → the caller folds this into 502 (mirrors the
//!   nginx upstream protocol error path)
//!
//! ```
//! use ngx_http::chunked::decode_chunked;
//!
//! let src = b"5\r\nhello\r\n0\r\n\r\n";
//! let (body, consumed) = decode_chunked(src).unwrap();
//! assert_eq!(body, b"hello");
//! assert_eq!(consumed, src.len()); // 完整消耗终止序列
//! ```

/// Chunked decoding errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkedError {
    /// Invalid size line (non-hex / missing / overflow).
    InvalidSize,
    /// Truncated data (chunk data or delimiter CRLF incomplete).
    Truncated,
    /// Non-CRLF delimiter after chunk data.
    InvalidDelimiter,
}

/// Fully-buffered decode: returns `(body, consumed bytes)`.
///
/// Consumed = end offset of the termination sequence (`0 CRLF` +
/// trailer section + final CRLF).
///
/// ```
/// use ngx_http::chunked::{decode_chunked, ChunkedError};
///
/// // Multi-chunk with chunk-ext and trailer
/// let src = b"3\r\nabc\r\n3\r\ndef\r\n0\r\nX: 1\r\n\r\n";
/// let (body, n) = decode_chunked(src).unwrap();
/// assert_eq!(body, b"abcdef");
/// assert_eq!(n, src.len()); // fully consumed (trailer included)
///
/// // Malformed → error (caller folds into 502)
/// assert!(matches!(decode_chunked(b"zz\r\n"), Err(ChunkedError::InvalidSize)));
/// ```
pub fn decode_chunked(data: &[u8]) -> Result<(Vec<u8>, usize), ChunkedError> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;

    loop {
        // size 行：hex [chunk-ext] CRLF
        let (size, ext_done) = parse_size_line(data, i)?;
        i = ext_done;

        if size == 0 {
            // last-chunk 已消费（含 CRLF）；进入 trailer 段
            break;
        }

        // chunk 数据
        if i + size as usize > data.len() {
            return Err(ChunkedError::Truncated);
        }
        out.extend_from_slice(&data[i..i + size as usize]);
        i += size as usize;

        // chunk 后分隔 CRLF
        if i + 2 > data.len() {
            return Err(ChunkedError::Truncated);
        }
        if &data[i..i + 2] != b"\r\n" {
            return Err(ChunkedError::InvalidDelimiter);
        }
        i += 2;
    }

    // trailer 段：忽略内容，至空行（末 CRLF）为止
    // （对照 RFC 7230 chunked-body = *chunk last-chunk trailer-part CRLF）
    loop {
        if i >= data.len() {
            return Err(ChunkedError::Truncated);
        }
        // 找行尾
        match find_line_end(data, i) {
            None => return Err(ChunkedError::Truncated),
            Some((line_end, after)) => {
                if line_end == i {
                    // 空行：trailer 段结束（末 CRLF 已含在 after 中）
                    i = after;
                    break;
                }
                // trailer 行：跳过（M5 不消费 trailer 头）
                i = after;
            }
        }
    }

    Ok((out, i))
}

/// 解析 size 行（hex 数字 + 可选 chunk-ext）；返回 (size, 行尾后位置)。
fn parse_size_line(data: &[u8], mut i: usize) -> Result<(u64, usize), ChunkedError> {
    let mut size: u64 = 0;
    let mut digits = 0;
    loop {
        if i >= data.len() {
            return Err(ChunkedError::Truncated);
        }
        let ch = data[i];
        if ch == b'\r' {
            // size 行结束（无 ext 或 ext 已跳过）
            if i + 1 >= data.len() || data[i + 1] != b'\n' {
                return Err(ChunkedError::Truncated);
            }
            if digits == 0 {
                return Err(ChunkedError::InvalidSize);
            }
            return Ok((size, i + 2));
        }
        if ch == b';' {
            // chunk-ext：跳过至 CRLF（对照 RFC chunk-ext 容忍）
            i += 1;
            while i < data.len() && data[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        let v = (ch as char).to_digit(16);
        match v {
            Some(d) => {
                size = size.saturating_mul(16).saturating_add(d as u64);
                digits += 1;
                i += 1;
            }
            None => return Err(ChunkedError::InvalidSize),
        }
    }
}

/// 找行尾：返回 (行内容结束位置, 行尾后位置)；无完整行 → None。
fn find_line_end(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i < data.len() {
        if data[i] == b'\n' {
            // 行尾 = \n（其前或为 \r）
            let mut end = i;
            if end > from && data[end - 1] == b'\r' {
                end -= 1;
            }
            return Some((end, i + 1));
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_decode() {
        let (body, n) = decode_chunked(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").unwrap();
        assert_eq!(body, b"hello world");
        assert_eq!(n, b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".len());
    }

    #[test]
    fn empty_and_single() {
        let (body, _) = decode_chunked(b"0\r\n\r\n").unwrap();
        assert!(body.is_empty());
        let (body, _) = decode_chunked(b"3\r\nabc\r\n0\r\n\r\n").unwrap();
        assert_eq!(body, b"abc");
    }

    #[test]
    fn chunk_extensions_ignored() {
        // chunk-ext（对照 RFC 7230 容忍）
        let (body, _) = decode_chunked(b"3;ext=1\r\nabc\r\n0\r\n\r\n").unwrap();
        assert_eq!(body, b"abc");
    }

    #[test]
    fn trailers_ignored() {
        let (body, n) =
            decode_chunked(b"3\r\nabc\r\n0\r\nX-Trailer: v\r\nAnother: w\r\n\r\nrest").unwrap();
        assert_eq!(body, b"abc");
        // 消费至 trailer 段末 CRLF；"rest" 留后续
        assert_eq!(
            n,
            b"3\r\nabc\r\n0\r\nX-Trailer: v\r\nAnother: w\r\n\r\n".len()
        );
    }

    #[test]
    fn hex_sizes_and_leading_zeros() {
        let big = vec![b'x'; 255];
        let mut msg = format!("{:x}\r\n", big.len()).into_bytes();
        msg.extend_from_slice(&big);
        msg.extend_from_slice(b"\r\n0\r\n\r\n");
        let (body, _) = decode_chunked(&msg).unwrap();
        assert_eq!(body, big);
        // 前导零
        let (body, _) = decode_chunked(b"003\r\nabc\r\n000\r\n\r\n").unwrap();
        assert_eq!(body, b"abc");
    }

    #[test]
    fn errors() {
        // 非法 size（非 hex）
        assert_eq!(
            decode_chunked(b"z\r\nabc\r\n0\r\n\r\n"),
            Err(ChunkedError::InvalidSize)
        );
        // 空 size 行
        assert_eq!(
            decode_chunked(b"\r\n0\r\n\r\n"),
            Err(ChunkedError::InvalidSize)
        );
        // 数据截断
        assert_eq!(
            decode_chunked(b"10\r\nabc\r\n0\r\n\r\n"),
            Err(ChunkedError::Truncated)
        );
        // chunk 后非 CRLF
        assert_eq!(
            decode_chunked(b"3\r\nabcXX0\r\n\r\n"),
            Err(ChunkedError::InvalidDelimiter)
        );
        // 无终止
        assert_eq!(decode_chunked(b"3\r\nabc"), Err(ChunkedError::Truncated));
    }

    #[test]
    fn binary_safe() {
        // 二进制内容（含 \r\n 字节序列）按长度切分不受影响
        let payload: Vec<u8> = (0..=255u8).collect();
        let mut msg = format!("{:x}\r\n", payload.len()).into_bytes();
        msg.extend_from_slice(&payload);
        msg.extend_from_slice(b"\r\n0\r\n\r\n");
        let (body, _) = decode_chunked(&msg).unwrap();
        assert_eq!(body, payload);
    }
}

/// 流式增量 chunked 解码器（对照 ngx_http_upstream 的上游 chunked
/// 响应流式处理：喂入原始字节 → 产出解码块；跨 feed 边界续解析）。
///
/// 状态机：Size（size 行累积）→ Data（n 字节）→ Crlf（块尾分隔）
/// → Size ...；size 0 → 完成（trailer 段忽略——对照全缓冲版语义，
/// 偏差记录：trailer 内容不透传客户端）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChunkPhase {
    Size,
    Data,
    Crlf,
    Done,
}

pub struct ChunkDecoder {
    phase: ChunkPhase,
    /// Size 相位行缓冲；Data 相位 chunk 数据累积
    line: Vec<u8>,
    /// Data 相位目标字节数
    need: usize,
    /// Crlf 相位累积（\r\n 可跨 feed 分界）
    tail: Vec<u8>,
}

impl ChunkDecoder {
    /// Create a fresh incremental decoder.
    pub fn new() -> Self {
        ChunkDecoder {
            phase: ChunkPhase::Size,
            line: Vec::new(),
            need: 0,
            tail: Vec::new(),
        }
    }

    /// Whether the terminating chunk has been consumed.
    pub fn done(&self) -> bool {
        self.phase == ChunkPhase::Done
    }

    /// Feed raw bytes; decoded output is appended to `out`.
    ///
    /// - `Ok(false)`: continue (not enough data yet)
    /// - `Ok(true)`: complete (terminating chunk seen)
    /// - `Err`: malformed (caller folds — during streaming the
    ///   headers are already sent → close the connection)
    ///
    /// ```
    /// use ngx_http::chunked::ChunkDecoder;
    ///
    /// let mut d = ChunkDecoder::new();
    /// let mut out = Vec::new();
    /// // Split across arbitrary boundaries
    /// assert!(!d.feed(b"5\r\nhel", &mut out).unwrap());
    /// assert!(d.feed(b"lo\r\n0\r\n\r\n", &mut out).unwrap());
    /// assert_eq!(out, b"hello");
    /// assert!(d.done());
    /// ```
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<bool, ChunkedError> {
        let mut i = 0;
        loop {
            match self.phase {
                ChunkPhase::Done => return Ok(true),
                ChunkPhase::Size => {
                    match data[i..].iter().position(|&b| b == b'\n') {
                        None => {
                            self.line.extend_from_slice(&data[i..]);
                            return Ok(false);
                        }
                        Some(p) => {
                            self.line.extend_from_slice(&data[i..i + p + 1]);
                            i += p + 1;
                            let (size, _) = parse_size_line(&self.line, 0)?;
                            self.line.clear();
                            if size == 0 {
                                // 终止块（trailer 忽略）
                                self.phase = ChunkPhase::Done;
                                return Ok(true);
                            }
                            if size > usize::MAX as u64 {
                                return Err(ChunkedError::InvalidSize);
                            }
                            self.need = size as usize;
                            self.phase = ChunkPhase::Data;
                        }
                    }
                }
                ChunkPhase::Data => {
                    let avail = data.len() - i;
                    let want = self.need - self.line.len();
                    let take = avail.min(want);
                    self.line.extend_from_slice(&data[i..i + take]);
                    i += take;
                    if self.line.len() < self.need {
                        return Ok(false);
                    }
                    self.phase = ChunkPhase::Crlf;
                }
                ChunkPhase::Crlf => {
                    let take = (2 - self.tail.len()).min(data.len() - i);
                    self.tail.extend_from_slice(&data[i..i + take]);
                    i += take;
                    if self.tail.len() < 2 {
                        return Ok(false);
                    }
                    if &self.tail[..] != b"\r\n" {
                        return Err(ChunkedError::InvalidDelimiter);
                    }
                    self.tail.clear();
                    out.append(&mut self.line);
                    self.need = 0;
                    self.phase = ChunkPhase::Size;
                }
            }
        }
    }
}

impl Default for ChunkDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod decoder_tests {
    use super::*;

    fn frames(chunks: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for c in chunks {
            v.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
            v.extend_from_slice(c);
            v.extend_from_slice(b"\r\n");
        }
        v.extend_from_slice(b"0\r\n\r\n");
        v
    }

    #[test]
    fn incremental_decode_whole() {
        let data = frames(&[b"hello", b"world"]);
        let mut d = ChunkDecoder::new();
        let mut out = Vec::new();
        let done = d.feed(&data, &mut out).unwrap();
        assert!(done);
        assert_eq!(out, b"helloworld");
    }

    #[test]
    fn incremental_decode_byte_by_byte() {
        let data = frames(&[b"abc", b"de"]);
        let mut d = ChunkDecoder::new();
        let mut out = Vec::new();
        let mut done = false;
        for &b in &data {
            done = d.feed(&[b], &mut out).unwrap();
        }
        assert!(done);
        assert_eq!(out, b"abcde");
    }

    #[test]
    fn incremental_decode_split_feed() {
        let data = frames(&[b"hello", b"world"]);
        let mut d = ChunkDecoder::new();
        let mut out = Vec::new();
        // 前半（size 行完整、数据不足）
        let cut = data.iter().position(|&b| b == b'\n').unwrap() + 3;
        assert!(!d.feed(&data[..cut], &mut out).unwrap());
        assert!(!d.done());
        assert!(d.feed(&data[cut..], &mut out).unwrap());
        assert_eq!(out, b"helloworld");
    }

    #[test]
    fn incremental_decode_empty_chunks() {
        // 空 chunk 序列（合法：0 字节块跳过）
        let data = frames(&[]);
        let mut d = ChunkDecoder::new();
        let mut out = Vec::new();
        assert!(d.feed(&data, &mut out).unwrap());
        assert!(out.is_empty());
    }

    #[test]
    fn incremental_decode_malformed() {
        // size 行非法
        let mut d = ChunkDecoder::new();
        let mut out = Vec::new();
        assert!(d.feed(b"zz\r\n", &mut out).is_err());
        // 数据后非 CRLF
        let mut d2 = ChunkDecoder::new();
        assert!(d2.feed(b"3\r\nabcXX", &mut out).is_err());
    }

    #[test]
    fn decoder_matches_full_decode() {
        // 属性对照：增量解码 == 全缓冲解码
        let cases: Vec<Vec<u8>> = vec![
            frames(&[b"a"]),
            frames(&[b"", b"", b"x"]),
            frames(&[b"0123456789", b"abc"]),
        ];
        for data in &cases {
            let (full, _) = decode_chunked(data).unwrap();
            let mut d = ChunkDecoder::new();
            let mut inc = Vec::new();
            d.feed(data, &mut inc).unwrap();
            assert_eq!(full, inc);
        }
    }
}

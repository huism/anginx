//! chunked 传输编码解码（RFC 7230 §4.1；对照 nginx 上游 chunked
//! 响应处理——proxy 收到 `Transfer-Encoding: chunked` 的上游响应时
//! 解码为普通 body）。
//!
//! # M5 范围
//!
//! - 解码（上游响应）：本模块；格式 `chunk = size [chunk-ext] CRLF
//!   data CRLF`，终止 `0 CRLF` + trailer 段（忽略 trailer 内容）+
//!   末 CRLF（对照 RFC 7230 chunked-body 结构）
//! - 编码（chunked 发送）：留流式响应阶段（M5 后续）
//! - 全缓冲式解码（M5.1）；流式增量解码留后续
//! - 畸形 chunked → 调用方折算 502（对照 nginx 上游协议错误路径）

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkedError {
    /// size 行非法（非 hex / 缺失 / 溢出）
    InvalidSize,
    /// 数据截断（chunk 数据或分隔 CRLF 不足）
    Truncated,
    /// chunk 数据后非 CRLF 分隔
    InvalidDelimiter,
}

/// 全缓冲解码：返回 (body, 已消费字节数)。
///
/// 已消费 = 至终止序列（`0 CRLF` + trailer 段 + 末 CRLF）结束位。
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

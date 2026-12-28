//! # URI normalization
//!
//! Mirrors nginx `ngx_http_parse_complex_uri`
//! (src/http/ngx_http_request.c):
//!
//! - `%XX` percent-decoding (invalid sequences kept as-is; decoded
//!   output is not decoded again)
//! - `/./` and `/../` segment folding (`..` past the root falls back
//!   to the root; `%2e%2e` participates in folding after decoding)
//! - `merge_slashes` (default on): `//` collapses to `/`
//! - `#` fragment cut (never sent upstream / to the filesystem)
//! - **Zero-copy fast path**: without complex/quoted markers the
//!   original slice is borrowed directly (mirrors nginx borrowing the
//!   original buffer pointer when unmarked)
//!
//! Design decision: the `plus` marker does not affect URI normalization
//! (`+` → space is query semantics only; nginx keeps `+` as-is in the
//! URI); merge_slashes is always on (per the default on; directive
//! support left for later).
//!
//! ```
//! use ngx_http::parse::UriFlags;
//! use ngx_http::uri::normalize;
//!
//! // Unmarked URIs pass through zero-copy
//! assert_eq!(&*normalize(b"/a/b", UriFlags::default()).unwrap(), b"/a/b");
//!
//! // Dot segments fold; merge slashes; fragment cut
//! let f = UriFlags { complex: true, ..Default::default() };
//! assert_eq!(&*normalize(b"/a/./b/../c", f).unwrap(), b"/a/c");
//! assert_eq!(&*normalize(b"/a//b#frag", f).unwrap(), b"/a/b");
//! ```

use std::borrow::Cow;

use crate::parse::UriFlags;

/// Normalization errors (mapped to 400 by the http layer, per the
/// nginx INVALID_REQUEST path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizeError {
    /// `%00` decodes to a NUL byte (per sw_quoted_second
    /// `ch == '\0'` → 400).
    NullByte,
    /// `..` walks past the URI head (per the sw_dot_dot overflow path
    /// → 400; security semantics: path-traversal attempt).
    DotDotOverflow,
}

/// Normalize a URI. Input must be the raw URI segment from request
/// line parsing (args/fragment handling excluded).
///
/// ```
/// use ngx_http::parse::UriFlags;
/// use ngx_http::uri::{normalize, NormalizeError};
///
/// // %2e%2e decodes to .. and folds: /a/%2e%2e/b → /b
/// let f = UriFlags { complex: true, quoted: true, ..Default::default() };
/// assert_eq!(&*normalize(b"/a/%2e%2e/b", f).unwrap(), b"/b");
///
/// // Traversal past root → error (400 upstream)
/// assert!(matches!(
///     normalize(b"/../x", f),
///     Err(NormalizeError::DotDotOverflow)
/// ));
/// ```
pub fn normalize(uri: &[u8], flags: UriFlags) -> Result<Cow<'_, [u8]>, NormalizeError> {
    // 零拷贝快路径（对照 nginx：无 complex/quoted 标记时借用原 buffer）
    if !flags.complex && !flags.quoted {
        return Ok(Cow::Borrowed(uri));
    }

    // 1. fragment 截断（仅字面 '#' 触发；'%23' 解码产物不截断——
    //    对照 nginx goto done 只在 p 读到字面 '#'）
    let uri = match uri.iter().position(|&b| b == b'#') {
        Some(pos) => &uri[..pos],
        None => uri,
    };

    // 2. 第一遍：%XX 解码。
    //    解码必须先于分段折叠——`%2f` 产物 '/' 要参与后续段处理，
    //    否则 "/a%2f..%2f..%2fetc" 类路径可穿越（对照 nginx 单遍状态机
    //    中解码字符经 quoted_state 重入 sw_dot/sw_dot_dot 逻辑的语义；
    //    两遍处理与之等价）。
    let decoded = decode_percent(uri)?;

    let has_leading_slash = decoded.first() == Some(&b'/');
    let trailing_slash = decoded.len() > 1 && decoded.ends_with(b"/");

    // 3. 第二遍：按 '/' 分段 + "." / ".." 折叠 + merge_slashes
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for raw_seg in decoded.split(|&b| b == b'/') {
        if raw_seg.is_empty() {
            // 空段：merge_slashes on → 丢弃（前导 '/' 由 has_leading_slash 表达）
            continue;
        }
        if raw_seg == b"." {
            continue; // /./ → 移除该段（对照 sw_dot 的 u-- 回退）
        }
        if raw_seg == b".." {
            if parts.is_empty() {
                // 对照 sw_dot_dot：u-=4 回退越过 URI 头 → INVALID_REQUEST
                return Err(NormalizeError::DotDotOverflow);
            }
            parts.pop();
            continue;
        }
        parts.push(raw_seg.to_vec());
    }

    // 4. 重组：/seg1/seg2/...（保留前导与结尾斜杠语义）
    let mut out = Vec::with_capacity(decoded.len() + 8);
    if has_leading_slash || parts.is_empty() {
        out.push(b'/');
    }
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(p);
    }
    if trailing_slash && !out.ends_with(b"/") {
        out.push(b'/');
    }
    Ok(Cow::Owned(out))
}

/// `%XX` decoding (mirrors the sw_quoted/sw_quoted_second states of
/// ngx_http_parse_complex_uri).
///
/// Semantics (verified against the vendor source):
/// - Decoding yields `%` or `#`: write the single decoded character;
///   the output buffer is never rescanned, so there is no double
///   decoding and no truncation (cf. nginx `*u++ = ch;
///   state = sw_usual`)
/// - Decoding yields `\0`: error (cf. `ch == '\0' →
///   INVALID_REQUEST`)
/// - Invalid `%` sequence: kept verbatim
/// - Other characters (including `/` and `.`): enter the second-pass
///   segmentation and take part in collapsing/merging naturally
fn decode_percent(seg: &[u8]) -> Result<Vec<u8>, NormalizeError> {
    let mut out = Vec::with_capacity(seg.len());
    let mut i = 0;
    while i < seg.len() {
        if seg[i] == b'%' && i + 2 < seg.len() {
            if let (Some(h), Some(l)) = (hex_val(seg[i + 1]), hex_val(seg[i + 2])) {
                let d = h * 16 + l;
                if d == 0 {
                    return Err(NormalizeError::NullByte);
                }
                out.push(d);
                i += 3;
                continue;
            }
            // 非法 % 序列：落到下方原样保留 '%'
        }
        out.push(seg[i]);
        i += 1;
    }
    Ok(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(complex: bool, quoted: bool) -> UriFlags {
        UriFlags {
            complex,
            quoted,
            plus: false,
        }
    }

    #[test]
    fn zero_copy_fast_path() {
        // 无标记 → 借用原切片（对照 nginx 零拷贝语义）
        let uri = b"/simple/path";
        let out = normalize(uri, flags(false, false)).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&out[..], uri);
    }

    #[test]
    fn percent_decoding() {
        let out = normalize(b"/a%20b%2F", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/a b/");
        // 非法序列原样
        let out = normalize(b"/x%zz/y%2", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/x%zz/y%2");
    }

    #[test]
    fn decoded_percent_not_redecoded() {
        // %25 解码出 '%'：写单个字符且输出不重扫（对照 nginx
        // sw_quoted_second ch=='%' → *u++ 单字符，不二次解码）
        let out = normalize(b"/%252e%252e/x", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/%2e%2e/x");
    }

    #[test]
    fn decoded_hash_not_truncate() {
        // %23 解码出 '#'：保留字符，不触发 fragment 截断
        // （对照 nginx：goto done 只在 p 读到字面 '#'）
        let out = normalize(b"/a%23b#c", flags(true, true)).unwrap();
        assert_eq!(&out[..], b"/a#b");
    }

    #[test]
    fn null_byte_rejected() {
        // 对照 sw_quoted_second ch=='\0' → INVALID_REQUEST
        assert_eq!(
            normalize(b"/a%00b", flags(false, true)),
            Err(NormalizeError::NullByte)
        );
    }

    #[test]
    fn decoded_dot_participates_in_folding() {
        // %2e%2e 解码为 ".." 参与折叠（对照 research 文档提醒 3）
        let out = normalize(b"/a/%2e%2e/b", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/b");
        let out = normalize(b"/%2e/a", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/a");
    }

    #[test]
    fn dot_slash_removal() {
        let out = normalize(b"/a/./b/./c", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/a/b/c");
    }

    #[test]
    fn dotdot_folding() {
        let out = normalize(b"/a/b/../c", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/a/c");
    }

    #[test]
    fn dotdot_overflow_rejected() {
        // 对照 sw_dot_dot：回退越过 URI 头 → INVALID_REQUEST（400）
        assert_eq!(
            normalize(b"/../x", flags(true, false)),
            Err(NormalizeError::DotDotOverflow)
        );
        assert_eq!(
            normalize(b"/a/../..", flags(true, false)),
            Err(NormalizeError::DotDotOverflow)
        );
    }

    #[test]
    fn merge_slashes() {
        let out = normalize(b"/a//b///c", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/a/b/c");
    }

    #[test]
    fn fragment_truncation() {
        let out = normalize(b"/a/b#frag", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/a/b");
    }

    #[test]
    fn trailing_slash_preserved() {
        let out = normalize(b"/a/b/", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/a/b/");
        let out = normalize(b"/a/./", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/a/");
    }

    #[test]
    fn root_paths() {
        let out = normalize(b"/", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/");
        let out = normalize(b"/.", flags(true, false)).unwrap();
        assert_eq!(&out[..], b"/");
        // "/.." 越界 → 错误（对照 nginx u-=4 越界）
        assert_eq!(
            normalize(b"/..", flags(true, false)),
            Err(NormalizeError::DotDotOverflow)
        );
    }

    #[test]
    fn complex_combined() {
        // 解码 + 折叠 + 合并 + 截断同时出现
        let out = normalize(b"/a%2f..//b/./c#x", flags(true, true)).unwrap();
        // %2f 解码为 '/' → 段 "/a"、".."、""、"b"、"."、"c"
        // 处理：a → ..(pop a) → b → c
        assert_eq!(&out[..], b"/b/c");
    }

    #[test]
    fn plus_preserved_as_is() {
        // plus 标记不触发处理（对照 nginx：URI 中 + 原样保留）
        let uri = b"/a+b";
        let out = normalize(
            uri,
            UriFlags {
                complex: false,
                quoted: false,
                plus: true,
            },
        )
        .unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&out[..], b"/a+b");
    }
}

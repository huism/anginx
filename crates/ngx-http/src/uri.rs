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
    // zero-copy fast path (cf. nginx: borrow the original buffer when no complex/quoted flag)
    if !flags.complex && !flags.quoted {
        return Ok(Cow::Borrowed(uri));
    }

    // 1. fragment truncation (only a literal '#' triggers it; a '%23' decode product does not —
    //    cf. nginx goto done reads a literal '#' at p)
    let uri = match uri.iter().position(|&b| b == b'#') {
        Some(pos) => &uri[..pos],
        None => uri,
    };

    // 2. first pass: %XX decoding.
    //    decoding must precede segment folding — a '/' produced by '%2f' must participate in
    //    the later segment handling, otherwise paths like "/a%2f..%2f..%2fetc" can traverse
    //    (cf. the nginx single-pass state machine where decoded characters re-enter the
    //    sw_dot/sw_dot_dot logic via quoted_state; the two-pass form is equivalent).
    let decoded = decode_percent(uri)?;

    let has_leading_slash = decoded.first() == Some(&b'/');
    let trailing_slash = decoded.len() > 1 && decoded.ends_with(b"/");

    // 3. second pass: split on '/' + "." / ".." folding + merge_slashes
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for raw_seg in decoded.split(|&b| b == b'/') {
        if raw_seg.is_empty() {
            // empty segment: merge_slashes on → drop (the leading '/' is expressed by has_leading_slash)
            continue;
        }
        if raw_seg == b"." {
            continue; // /./ → remove the segment (cf. the sw_dot u-- back-up)
        }
        if raw_seg == b".." {
            if parts.is_empty() {
                // cf. sw_dot_dot: u-=4 backing past the URI head → INVALID_REQUEST
                return Err(NormalizeError::DotDotOverflow);
            }
            parts.pop();
            continue;
        }
        parts.push(raw_seg.to_vec());
    }

    // 4. reassemble: /seg1/seg2/... (leading and trailing slash semantics kept)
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
            // illegal % sequence: fall through to keep '%' verbatim below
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
        // no flag → borrow the original slice (cf. the nginx zero-copy semantics)
        let uri = b"/simple/path";
        let out = normalize(uri, flags(false, false)).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&out[..], uri);
    }

    #[test]
    fn percent_decoding() {
        let out = normalize(b"/a%20b%2F", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/a b/");
        // illegal sequence kept verbatim
        let out = normalize(b"/x%zz/y%2", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/x%zz/y%2");
    }

    #[test]
    fn decoded_percent_not_redecoded() {
        // '%25' decodes to '%': write a single character without rescanning the output (cf. nginx
        // sw_quoted_second ch=='%' → *u++ single character, no second decode)
        let out = normalize(b"/%252e%252e/x", flags(false, true)).unwrap();
        assert_eq!(&out[..], b"/%2e%2e/x");
    }

    #[test]
    fn decoded_hash_not_truncate() {
        // '%23' decodes to '#': keep the character, no fragment truncation
        // (cf. nginx: goto done reads a literal '#' at p only)
        let out = normalize(b"/a%23b#c", flags(true, true)).unwrap();
        assert_eq!(&out[..], b"/a#b");
    }

    #[test]
    fn null_byte_rejected() {
        // cf. sw_quoted_second ch=='\0' → INVALID_REQUEST
        assert_eq!(
            normalize(b"/a%00b", flags(false, true)),
            Err(NormalizeError::NullByte)
        );
    }

    #[test]
    fn decoded_dot_participates_in_folding() {
        // '%2e%2e' decodes to ".." and participates in folding (cf. research note 3)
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
        // cf. sw_dot_dot: backing past the URI head → INVALID_REQUEST (400)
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
        // "/.." out of bounds → error (cf. the nginx u-=4 overrun)
        assert_eq!(
            normalize(b"/..", flags(true, false)),
            Err(NormalizeError::DotDotOverflow)
        );
    }

    #[test]
    fn complex_combined() {
        // decoding + folding + merging + truncation all at once
        let out = normalize(b"/a%2f..//b/./c#x", flags(true, true)).unwrap();
        // '%2f' decodes to '/' → segments "/a", "..", "", "b", ".", "c"
        // processing: a → ..(pop a) → b → c
        assert_eq!(&out[..], b"/b/c");
    }

    #[test]
    fn plus_preserved_as_is() {
        // the plus flag does not trigger processing (cf. nginx: '+' kept verbatim in the URI)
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

//! # gzip compression decisions and execution
//!
//! Mirrors nginx `src/http/modules/ngx_http_gzip_module.c`.
//!
//! # Matching semantics (confirmed against the vendor source)
//!
//! - `gzip_types`: the `*` special argument → any MIME type (cf. the
//!   `(void *)-1` sentinel of ngx_http_types_slot); otherwise
//!   case-insensitive exact match (cf. the ngx_http_test_content_type
//!   hash lookup — nginx has no `text/*` wildcard); Content-Type
//!   takes the segment before `;` (parameters ignored)
//! - `Accept-Encoding` parsing: token list + `q=` values (q=0
//!   excluded; a subset of ngx_http_gzip_module's accept_encoding
//!   check)
//! - Status set {200, 403, 404} (cf. the status check chain of
//!   ngx_http_gzip_filter_header_filter); 206 Range responses are
//!   not compressed (not in the set — Range + gzip are naturally
//!   mutually exclusive, cf. vendor); existing Content-Encoding /
//!   short responses are skipped
//! - `gzip_vary` implemented (nginx default off)
//! - Compression level mirrors `gzip_comp_level` (default 1, max 9)
//!
//! ```
//! use ngx_http::gzip::{compress, should_compress, GzipConfig};
//!
//! let cfg = GzipConfig::default(); // off by default
//! assert!(!should_compress(&cfg, Some("text/html"), 100, Some(b"gzip")));
//!
//! let mut on = cfg.clone();
//! on.enabled = true;
//! assert!(should_compress(&on, Some("text/html"), 100, Some(b"gzip")));
//! assert!(!should_compress(&on, Some("image/png"), 100, Some(b"gzip")));
//!
//! // Compress + roundtrip via flate2
//! let data = std::iter::repeat_n(b'a', 200).collect::<Vec<u8>>();
//! let gz = compress(&data, 1).unwrap();
//! use std::io::Read;
//! let mut out = Vec::new();
//! flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut out).unwrap();
//! assert_eq!(out, data);
//! ```

use std::io::Write;

use flate2::write::GzEncoder;
use flate2::Compression;

/// gzip configuration (effective values after http/server/location
/// three-level resolution).
///
/// Defaults mirror nginx: off, types `[text/html]`, min_length 20,
/// comp_level 1, vary off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GzipConfig {
    /// The `gzip` directive (default off, per nginx).
    pub enabled: bool,
    /// `gzip_types` (nginx defaults to text/html only — the "text/html
    /// always compressible" semantics fold into this list default).
    pub types: Vec<String>,
    /// `gzip_min_length` (nginx default 20).
    pub min_length: usize,
    /// `gzip_comp_level` (nginx default 1).
    pub comp_level: u32,
    /// `gzip_vary on/off` (per ngx_http_core_module.c gzip_vary;
    /// default off — compressed responses then omit
    /// `Vary: Accept-Encoding`).
    pub vary: bool,
}

impl Default for GzipConfig {
    fn default() -> Self {
        GzipConfig {
            enabled: false,
            types: vec!["text/html".into()],
            min_length: 20,
            comp_level: 1,
            vary: false,
        }
    }
}

/// Compression decision (mirrors the ngx_http_gzip_module skip-condition
/// chain):
///
/// - enabled and status 200 (caller-guaranteed)
/// - no existing Content-Encoding (caller-guaranteed: error pages /
///   304 never arrive here)
/// - body length >= min_length
/// - Content-Type matches types
/// - Accept-Encoding contains gzip (q != 0)
///
/// ```
/// use ngx_http::gzip::{should_compress, GzipConfig};
///
/// let mut cfg = GzipConfig::default();
/// cfg.enabled = true;
/// // q=0 excludes; garbage tolerated
/// assert!(!should_compress(&cfg, Some("text/html"), 100, Some(b"gzip;q=0")));
/// assert!(should_compress(&cfg, Some("text/html; charset=utf-8"), 100, Some(b"deflate, gzip")));
/// ```
pub fn should_compress(
    cfg: &GzipConfig,
    content_type: Option<&str>,
    body_len: usize,
    accept_encoding: Option<&[u8]>,
) -> bool {
    if !cfg.enabled || body_len < cfg.min_length {
        return false;
    }
    // Content-Type matching (cf. gzip_types; take the part before ';' and ignore parameters)
    let ct = match content_type {
        Some(t) => t.split(';').next().unwrap_or(t).trim(),
        None => return false,
    };
    if !type_matches(&cfg.types, ct) {
        return false;
    }
    // Accept-Encoding check (cf. the q-value semantics of ngx_http_gzip_module)
    match accept_encoding {
        Some(ae) => accept_encoding_has_gzip(ae),
        None => false,
    }
}

/// gzip_types matching (cf. ngx_http_types_slot +
/// ngx_http_test_content_type: the `*` sentinel matches any type;
/// otherwise case-insensitive exact match — nginx has no `text/*`
/// wildcard form).
pub fn type_matches(types: &[String], ct: &str) -> bool {
    types.iter().any(|t| t == "*" || t.eq_ignore_ascii_case(ct))
}

/// Whether Accept-Encoding contains a valid gzip (token list + q
/// values; q=0 excluded).
fn accept_encoding_has_gzip(ae: &[u8]) -> bool {
    let s = String::from_utf8_lossy(ae);
    for part in s.split(',') {
        let mut tokens = part.split(';');
        let token = tokens.next().unwrap_or("").trim();
        if !token.eq_ignore_ascii_case("gzip") {
            continue;
        }
        // q value (cf. the ngx_http_parse_accept_header subset): default 1;
        // q=0 → excluded
        for param in tokens {
            let p = param.trim();
            if let Some(rest) = p.strip_prefix('q') {
                let rest = rest.trim_start_matches('=');
                if let Ok(v) = rest.parse::<f32>() {
                    return v > 0.0;
                }
            }
        }
        return true;
    }
    false
}

/// Run the compression (mirrors the ngx_http_gzip_module gzip chain;
/// the flate2 level comes from `comp_level`, clamped to 0..=9).
///
/// ```
/// use ngx_http::gzip::compress;
///
/// // Out-of-range levels clamp instead of failing
/// assert!(compress(b"data", 99).is_ok());
/// assert!(compress(b"", 1).is_ok());
/// ```
pub fn compress(data: &[u8], comp_level: u32) -> std::io::Result<Vec<u8>> {
    let level = comp_level.min(9);
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(level));
    enc.write_all(data)?;
    enc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GzipConfig {
        GzipConfig {
            enabled: true,
            types: vec!["text/html".into(), "text/plain".into()],
            min_length: 4,
            comp_level: 1,
            vary: false,
        }
    }

    #[test]
    fn default_config_matches_nginx() {
        let d = GzipConfig::default();
        assert!(!d.enabled, "gzip 缺省 off");
        assert_eq!(d.types, vec!["text/html"]);
        assert_eq!(d.min_length, 20);
        assert_eq!(d.comp_level, 1);
    }

    #[test]
    fn should_compress_decisions() {
        let c = cfg();
        // all conditions met
        assert!(should_compress(
            &c,
            Some("text/html"),
            100,
            Some(b"gzip, deflate")
        ));
        // disabled
        let mut c2 = c.clone();
        c2.enabled = false;
        assert!(!should_compress(&c2, Some("text/html"), 100, Some(b"gzip")));
        // short response
        assert!(!should_compress(&c, Some("text/html"), 3, Some(b"gzip")));
        // type mismatch
        assert!(!should_compress(&c, Some("image/png"), 100, Some(b"gzip")));
        // no Accept-Encoding
        assert!(!should_compress(&c, Some("text/html"), 100, None));
        // AE without gzip
        assert!(!should_compress(
            &c,
            Some("text/html"),
            100,
            Some(b"deflate")
        ));
        // Content-Type with parameters (charset)
        assert!(should_compress(
            &c,
            Some("text/html; charset=utf-8"),
            100,
            Some(b"gzip")
        ));
    }

    #[test]
    fn accept_encoding_q_values() {
        assert!(accept_encoding_has_gzip(b"gzip"));
        assert!(accept_encoding_has_gzip(b"gzip;q=0.8"));
        assert!(!accept_encoding_has_gzip(b"gzip;q=0"));
        assert!(accept_encoding_has_gzip(b"deflate, gzip;q=0.5"));
        assert!(!accept_encoding_has_gzip(b"deflate, gzip;q=0, br"));
        assert!(accept_encoding_has_gzip(b"GZIP"));
    }

    #[test]
    fn gzip_types_matching() {
        let types = vec!["text/html".to_string(), "text/css".to_string()];
        assert!(type_matches(&types, "text/html"));
        // case-insensitive (cf. the hash lowercasing)
        assert!(type_matches(&types, "TEXT/CSS"));
        // no wildcard (cf. the vendor exact match)
        assert!(!type_matches(&types, "text/*"));
        assert!(!type_matches(&types, "image/png"));
        // the `*` sentinel → any type (cf. types_slot (void*)-1)
        let any = vec!["*".to_string()];
        assert!(type_matches(&any, "application/json"));
        assert!(type_matches(&any, "text/html"));
    }

    #[test]
    fn compress_roundtrip() {
        let data = b"hello gzip world".repeat(10);
        let gz = compress(&data, 1).unwrap();
        // gzip magic
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        // decompression verification (flate2 read)
        let mut dec = flate2::read::GzDecoder::new(&gz[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn compress_level_clamped() {
        // comp_level > 9 clamps without panicking
        let gz = compress(b"data", 99).unwrap();
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
    }
}

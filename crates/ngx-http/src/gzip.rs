//! gzip 压缩决策与执行（对照 nginx `src/http/modules/
//! ngx_http_gzip_module.c`）。
//!
//! # M4 简化决策
//!
//! - `gzip_types` 匹配：精确 MIME 子集（对照 nginx 的
//!   `*.` 通配/完整模式匹配留后续）；Content-Type 取 `;` 前段
//! - `Accept-Encoding` 解析：token 列表 + `q=` 值（q=0 排除；
//!   对照 ngx_http_gzip_module 的 accept_encoding 检查子集）
//! - 仅对 200 响应压缩（对照：非 200 / 已有 Content-Encoding /
//!   短响应跳过；206 range + gzip 交互留后续）
//! - `gzip_vary` 不实现（nginx 缺省 off）
//! - 压缩级别对照 `gzip_comp_level`（缺省 1，上限 9）

use std::io::Write;

use flate2::write::GzEncoder;
use flate2::Compression;

/// gzip 配置（http/server/location 三级解析后的有效值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GzipConfig {
    /// `gzip` 指令（缺省 off，对照 nginx）
    pub enabled: bool,
    /// `gzip_types`（对照 nginx 缺省仅 text/html——text/html 恒压缩
    /// 的语义并入本列表缺省值）
    pub types: Vec<String>,
    /// `gzip_min_length`（对照 nginx 缺省 20）
    pub min_length: usize,
    /// `gzip_comp_level`（对照 nginx 缺省 1）
    pub comp_level: u32,
    /// `gzip_vary on/off`（对照 ngx_http_core_module.c gzip_vary；
    /// 缺省 off——压缩响应附加 Vary: Accept-Encoding）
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

/// 压缩决策（对照 ngx_http_gzip_module 的跳过条件链）：
/// - enabled 且 status 200（调用方保证）
/// - 无已有 Content-Encoding（调用方保证：错误页/304 不进来）
/// - body 长度 >= min_length
/// - Content-Type 命中 types
/// - Accept-Encoding 含 gzip（q != 0）
pub fn should_compress(
    cfg: &GzipConfig,
    content_type: Option<&str>,
    body_len: usize,
    accept_encoding: Option<&[u8]>,
) -> bool {
    if !cfg.enabled || body_len < cfg.min_length {
        return false;
    }
    // Content-Type 匹配（对照 gzip_types；取 ';' 前段忽略参数）
    let ct = match content_type {
        Some(t) => t.split(';').next().unwrap_or(t).trim(),
        None => return false,
    };
    if !cfg.types.iter().any(|t| t == ct) {
        return false;
    }
    // Accept-Encoding 检查（对照 ngx_http_gzip_module 的 q 值语义）
    match accept_encoding {
        Some(ae) => accept_encoding_has_gzip(ae),
        None => false,
    }
}

/// Accept-Encoding 是否含有效 gzip（token 列表 + q 值；q=0 排除）。
fn accept_encoding_has_gzip(ae: &[u8]) -> bool {
    let s = String::from_utf8_lossy(ae);
    for part in s.split(',') {
        let mut tokens = part.split(';');
        let token = tokens.next().unwrap_or("").trim();
        if !token.eq_ignore_ascii_case("gzip") {
            continue;
        }
        // q 值（对照 ngx_http_parse_accept_header 子集）：缺省 1；
        // q=0 → 排除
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

/// 压缩执行（对照 ngx_http_gzip_module 的 gzip 链；flate2 缺省
/// 级别由 comp_level 指定，钳制 0..=9）。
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
        // 全条件满足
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
        // 短响应
        assert!(!should_compress(&c, Some("text/html"), 3, Some(b"gzip")));
        // 类型不匹配
        assert!(!should_compress(&c, Some("image/png"), 100, Some(b"gzip")));
        // 无 Accept-Encoding
        assert!(!should_compress(&c, Some("text/html"), 100, None));
        // AE 无 gzip
        assert!(!should_compress(
            &c,
            Some("text/html"),
            100,
            Some(b"deflate")
        ));
        // Content-Type 带参数（charset）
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
    fn compress_roundtrip() {
        let data = b"hello gzip world".repeat(10);
        let gz = compress(&data, 1).unwrap();
        // gzip 魔数
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        // 解压验证（flate2 read）
        let mut dec = flate2::read::GzDecoder::new(&gz[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn compress_level_clamped() {
        // comp_level > 9 钳制不 panic
        let gz = compress(b"data", 99).unwrap();
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
    }
}

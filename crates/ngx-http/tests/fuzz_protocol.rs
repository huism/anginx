//! Fuzz tests for the ngx-http protocol/module layer (stable Rust,
//! no libFuzzer dependency).
//!
//! Deterministic PRNG (xorshift64*) covers:
//!
//! - **h2 frames**: write_frame → parse_frame round-trip; random
//!   bytes never crash; parse_settings / parse_window_update
//!   structure and round-trip
//! - **HPACK**: encode → decode round-trip (:status pseudo-header +
//!   header order preserved, including the extended-integer path for
//!   values ≥127 bytes); random block decoding never crashes
//! - **HTTP dates**: format_http_date → parse_http_time round-trip;
//!   random strings and extremes never crash
//! - **gzip**: compress → GzDecoder decompress round-trip;
//!   should_compress decision matrix + random Accept-Encoding never
//!   crash
//! - **response**: serialize across all u16 statuses / random
//!   headers / bodies never crashes + structural assertions (status
//!   line prefix / Server / CL / Connection); error_page 4xx/5xx
//! - **access_log**: format_combined matches hand-built output
//!   (property); format_time_local extremes never crash
//! - **proxy**: build_proxy_request structural invariants (excluded
//!   headers / CL / body tail); body_framing decision matrix;
//!   filter_response_headers hidden-header filtering;
//!   proxy_host_header port rules

use std::io::Read;

use ngx_http::access_log::{format_combined, format_time_local, LogFields};
use ngx_http::gzip::{compress, should_compress, GzipConfig};
use ngx_http::h2::frame::{
    parse_frame, parse_settings, parse_window_update, write_frame, FrameType, FRAME_HEADER_LEN,
};
use ngx_http::h2::hpack::{encode as hpack_encode, HpackDecoder};
use ngx_http::http_date::parse_http_time;
use ngx_http::parse::{HttpVersion, Method, ParsedHeader};
use ngx_http::proxy::{
    body_framing, build_proxy_request, filter_response_headers, proxy_host_header, BodyFraming,
};
use ngx_http::response::{error_page, format_http_date, reason_phrase, HttpResponse};

// ---------------------------------------------------------------------------
// deterministic PRNG (isomorphic with fuzz_parsers.rs)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15 | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        debug_assert!(n > 0);
        (self.next_u64() % n as u64) as usize
    }
    fn byte(&mut self) -> u8 {
        (self.next_u64() >> 33) as u8
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const SEEDS: [u64; 4] = [1, 0xDEAD_BEEF_CAFE_BABE, 42, 0xFFFF_FFFF_FFFF_FFFF];

fn rand_bytes(rng: &mut Rng, max_len: usize) -> Vec<u8> {
    let len = rng.below(max_len + 1);
    (0..len).map(|_| rng.byte()).collect()
}

/// Random printable ASCII string (for &str inputs).
fn rand_str(rng: &mut Rng, max_len: usize) -> String {
    let n = rng.below(max_len + 1);
    (0..n).map(|_| (b' ' + rng.byte() % 95) as char).collect()
}

// ---------------------------------------------------------------------------
// h2 frames
// ---------------------------------------------------------------------------

const VALID_FRAME_TYPES: [FrameType; 10] = [
    FrameType::Data,
    FrameType::Headers,
    FrameType::Priority,
    FrameType::RstStream,
    FrameType::Settings,
    FrameType::PushPromise,
    FrameType::Ping,
    FrameType::GoAway,
    FrameType::WindowUpdate,
    FrameType::Continuation,
];

#[test]
fn fuzz_h2_frame_roundtrip() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let kind = *rng.pick(&VALID_FRAME_TYPES);
            // safe flag bits (END_STREAM/END_HEADERS combinations); avoid PADDING
            // (which involves payload-stripping semantics)
            let fl = [0u8, 1, 4, 5][rng.below(4)];
            // stream_id: nonzero (use | 1 rather than +1 to avoid carrying into the MSB)
            let stream_id = (rng.next_u64() as u32 & 0x7FFF_FFFF) | 1;
            let payload = rand_bytes(&mut rng, 2000);

            let mut out = Vec::new();
            write_frame(kind, fl, stream_id, &payload, &mut out);
            assert!(out.len() >= FRAME_HEADER_LEN);
            match parse_frame(&out) {
                Ok(Some(f)) => {
                    assert_eq!(f.kind, kind, "kind 不一致");
                    assert_eq!(f.flags, fl, "flags 不一致");
                    assert_eq!(f.stream_id, stream_id, "stream_id 不一致");
                    assert_eq!(f.payload, payload, "payload 不一致");
                    assert_eq!(f.has_end_stream(), fl & 1 != 0);
                    assert_eq!(f.has_end_headers(), fl & 4 != 0);
                }
                Ok(None) => panic!("完整帧解析为 None"),
                Err(e) => panic!("合法帧解析报错 {:?}（kind={:?}）", e, kind),
            }

            // R bit set (stream_id MSB=1) → cf. the nginx parse_sid masking rather than
            // erroring: parsed id = original id & 0x7fffffff (old fuzz-found bug:
            // it once mis-checked the last byte's top bit, rejecting legal frames)
            let sid_msb = (rng.next_u64() as u32 & 0x7FFF_FFFF) | 0x8000_0000;
            let mut out2 = Vec::new();
            write_frame(kind, fl, sid_msb, &payload, &mut out2);
            match parse_frame(&out2) {
                Ok(Some(f)) => {
                    assert_eq!(
                        f.stream_id,
                        sid_msb & 0x7FFF_FFFF,
                        "R 位屏蔽语义不符（kind={:?}）",
                        kind
                    );
                }
                Ok(None) => panic!("完整帧解析为 None"),
                Err(e) => panic!("R 位置位帧应屏蔽而非报错: {:?}", e),
            }
        }
    }
}

#[test]
fn fuzz_h2_frame_random_bytes() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..2048 {
            let mut data = rand_bytes(&mut rng, 40);
            if rng.below(3) == 0 {
                // interleave legal frame-header shapes to raise Some-path coverage
                let kind_byte = rng.byte() % 16;
                let len = rng.below(20) as u32;
                data.clear();
                data.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
                data.push(kind_byte);
                data.push(rng.byte());
                data.extend_from_slice(&rng.next_u64().to_be_bytes()[..4]);
                data.extend(rand_bytes(&mut rng, 30));
            }
            if let Ok(Some(f)) = parse_frame(&data) {
                // Some-path structural assertions
                let _ = &f.payload;
                assert!(f.payload.len() <= 65535);
            }
        }
    }
}

#[test]
fn fuzz_h2_settings_and_window_update() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            // random bytes → no crash
            let data = rand_bytes(&mut rng, 40);
            let _ = parse_settings(&data);
            let _ = parse_window_update(&data);

            // full SETTINGS payload round-trip (6 bytes/item: id BE u16 + value BE u32)
            let n = rng.below(5);
            let mut payload = Vec::new();
            let mut expect = Vec::new();
            for _ in 0..n {
                let id = (rng.next_u64() & 0xFFFF) as u16;
                let val = (rng.next_u64() & 0xFFFF_FFFF) as u32;
                payload.extend_from_slice(&id.to_be_bytes());
                payload.extend_from_slice(&val.to_be_bytes());
                expect.push((id, val));
            }
            let got = parse_settings(&payload);
            assert_eq!(got, expect, "SETTINGS 往返不一致");

            // WINDOW_UPDATE 4-byte round-trip (< 2^31 to avoid reserved-bit/limit interference)
            let inc = (rng.next_u64() & 0x7FFF_FFFF) as u32;
            assert_eq!(parse_window_update(&inc.to_be_bytes()), Some(inc));
        }
    }
}

// ---------------------------------------------------------------------------
// HPACK
// ---------------------------------------------------------------------------

fn hpack_name_pool(rng: &mut Rng) -> Vec<u8> {
    // no ':' prefix (pseudo-headers are handled by the encoder's :status path); includes common static-table names
    // (triggering index/escape paths) and new names (literal path)
    let base: &[&str] = &[
        "content-type",
        "user-agent",
        "accept",
        "authorization",
        "cache-control",
        "accept-encoding",
        "x-custom-abc",
        "x-a",
    ];
    let name = if rng.below(2) == 0 {
        rng.pick(base).as_bytes().to_vec()
    } else {
        rand_bytes(rng, 12)
            .into_iter()
            .map(|b| b & 0x7F) // printable-ish ASCII, avoiding ':'
            .map(|b| if b == b':' { b'b' } else { b })
            .collect()
    };
    if name.is_empty() {
        return b"x".to_vec();
    }
    name
}

#[test]
fn fuzz_hpack_roundtrip() {
    const COMMON: [u16; 7] = [200, 204, 206, 304, 400, 404, 500];
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let status = if rng.below(2) == 0 {
                *rng.pick(&COMMON)
            } else {
                100 + (rng.next_u64() % 500) as u16
            };
            let n = rng.below(5);
            let mut headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            for _ in 0..n {
                let name = hpack_name_pool(&mut rng);
                // value lengths covering <127 and ≥127 (extended-integer path)
                let vlen = if rng.below(4) == 0 {
                    127 + rng.below(80)
                } else {
                    rng.below(100)
                };
                headers.push((name, rand_bytes(&mut rng, vlen)));
            }

            let refs: Vec<(&[u8], &[u8])> = headers
                .iter()
                .map(|(n, v)| (n.as_slice(), v.as_slice()))
                .collect();
            let block = hpack_encode(status, &refs);

            let mut dec = HpackDecoder::new();
            let got = match dec.decode(&block) {
                Ok(g) => g,
                Err(e) => panic!(
                    "encode→decode 失败 {:?}（status={}，{} 头）: {:?}",
                    e, status, n, block
                ),
            };

            // expected: :status pseudo-header first + original header order preserved
            let mut expect: Vec<(Vec<u8>, Vec<u8>)> =
                vec![(b":status".to_vec(), status.to_string().into_bytes())];
            expect.extend(headers.iter().cloned());
            assert_eq!(got.len(), expect.len(), "头数不一致: {:?}", got);
            for (g, e) in got.iter().zip(&expect) {
                assert_eq!(g, e, "头不一致");
            }
        }
    }
}

#[test]
fn fuzz_hpack_decode_random_blocks() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..2048 {
            let block = rand_bytes(&mut rng, 60);
            let mut dec = HpackDecoder::new();
            // passing means no crash (Err is a legitimate outcome: InvalidIndex/truncation etc.)
            let _ = dec.decode(&block);
            // dynamic-table size directives randomly disturb subsequent decoding
            if rng.below(4) == 0 {
                dec.set_max_table_size(rng.below(4096));
                let _ = dec.decode(&rand_bytes(&mut rng, 30));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP date
// ---------------------------------------------------------------------------

#[test]
fn fuzz_http_date_roundtrip() {
    // round-trip over 2000-01-01 .. 2100-01-01
    const LO: u64 = 946_684_800;
    const HI: u64 = 4_102_444_800;
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let secs = LO + rng.next_u64() % (HI - LO);
            let s = format_http_date(secs);
            match parse_http_time(&s) {
                Some(v) => assert_eq!(v, secs, "往返不一致: {} → {}", secs, s),
                None => panic!("合法日期解析失败: {} ← {}", secs, s),
            }
        }
    }
}

#[test]
fn fuzz_http_date_extremes_and_garbage() {
    // extremes: no crash (output shape unconstrained)
    for extreme in [
        0u64,
        1,
        i64::MAX as u64,
        (i64::MIN as u64) >> 1,
        86_399,
        86_400,
        86_401,
        u64::MAX,
        u64::MAX / 2,
    ] {
        let s = format_http_date(extreme);
        let _ = parse_http_time(&s);
    }
    // random strings → Option, no crash
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..1024 {
            let mut s = rand_bytes(&mut rng, 40);
            if rng.below(3) == 0 {
                s.extend_from_slice(b"Sun, 27 Dec 2026 16:20:00 GMT");
            }
            let input = String::from_utf8_lossy(&s).into_owned();
            let _ = parse_http_time(&input);
        }
    }
    // structured mutation: valid-date deformations
    let base = b"Sun, 27 Dec 2026 16:20:00 GMT";
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..256 {
            let mut v = base.to_vec();
            let muts = rng.below(4);
            for _ in 0..muts {
                let pos = rng.below(v.len());
                match rng.below(3) {
                    0 => v[pos] = rng.byte(),
                    1 => {
                        v.remove(pos);
                    }
                    _ => v.insert(pos, rng.byte()),
                }
            }
            let input = String::from_utf8_lossy(&v).into_owned();
            let _ = parse_http_time(&input);
        }
    }
}

// ---------------------------------------------------------------------------
// gzip
// ---------------------------------------------------------------------------

#[test]
fn fuzz_gzip_roundtrip() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..256 {
            // data shapes: pure random / repeating patterns (compressible) / mixed
            let data = match rng.below(3) {
                0 => rand_bytes(&mut rng, 300),
                1 => {
                    let c = rng.byte();
                    vec![c; rng.below(400)]
                }
                _ => {
                    let mut v = rand_bytes(&mut rng, 100);
                    v.extend(std::iter::repeat_n(b'x', rng.below(200)));
                    v
                }
            };
            let level = (rng.below(13)) as u32; // 0..=12 (the implementation clamps to ≤9)
            let gz = compress(&data, level).expect("compress 失败");
            let mut dec = flate2::read::GzDecoder::new(&gz[..]);
            let mut back = Vec::new();
            dec.read_to_end(&mut back).expect("解压失败");
            assert_eq!(back, data, "gzip 往返不一致（level={}）", level);
        }
    }
}

#[test]
fn fuzz_gzip_should_compress() {
    let cfg = GzipConfig {
        enabled: true,
        types: vec!["text/html".into(), "text/plain".into()],
        min_length: 20,
        comp_level: 1,
        vary: false,
    };
    // decision matrix (cf. the ngx_http_gzip_module skip-condition chain)
    assert!(should_compress(&cfg, Some("text/html"), 100, Some(b"gzip")));
    assert!(should_compress(
        &cfg,
        Some("text/html; charset=utf-8"),
        100,
        Some(b"gzip")
    ));
    assert!(should_compress(
        &cfg,
        Some("text/html"),
        20,
        Some(b"deflate, gzip")
    ));
    assert!(should_compress(&cfg, Some("text/html"), 20, Some(b"GZIP")));
    assert!(!should_compress(
        &cfg,
        Some("text/html"),
        100,
        Some(b"gzip;q=0")
    ));
    assert!(!should_compress(
        &cfg,
        Some("text/html"),
        100,
        Some(b"gzip;q=0.0")
    ));
    assert!(!should_compress(&cfg, Some("text/html"), 100, None));
    assert!(!should_compress(&cfg, None, 100, Some(b"gzip")));
    assert!(!should_compress(
        &cfg,
        Some("image/png"),
        100,
        Some(b"gzip")
    ));
    assert!(!should_compress(&cfg, Some("text/html"), 19, Some(b"gzip")));
    let off = GzipConfig {
        enabled: false,
        ..cfg.clone()
    };
    assert!(!should_compress(
        &off,
        Some("text/html"),
        100,
        Some(b"gzip")
    ));

    // random Accept-Encoding → no crash
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let mut ae = rand_bytes(&mut rng, 30);
            if rng.below(2) == 0 {
                let frag: &[u8] = if rng.below(2) == 0 {
                    b"gzip"
                } else {
                    b"gzip;q=0"
                };
                let pos = rng.below(ae.len() + 1);
                ae = [ae[..pos].to_vec(), frag.to_vec(), ae[pos..].to_vec()].concat();
            }
            let _ = should_compress(&cfg, Some("text/html"), 100, Some(&ae));
        }
    }
}

// ---------------------------------------------------------------------------
// response
// ---------------------------------------------------------------------------

#[test]
fn fuzz_response_serialize() {
    const VERSIONS: [HttpVersion; 3] = [
        HttpVersion::HTTP_1_1,
        HttpVersion::HTTP_1_0,
        HttpVersion { major: 2, minor: 0 },
    ];
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let version = *rng.pick(&VERSIONS);
            let status = rng.below(60_000) as u16;
            let body = rand_bytes(&mut rng, 200);
            let now = rng.next_u64() % 5_000_000_000;
            let keep_alive = rng.below(2) == 0;

            let mut resp = HttpResponse::new(version, status);
            // random extra headers (excluding Content-Length/Connection/Server —
            // the auto-fill path is asserted separately)
            let n = rng.below(4);
            for _ in 0..n {
                resp = resp.with_header(&rand_str(&mut rng, 16), &rand_str(&mut rng, 24));
            }
            resp = resp.with_body(body.clone());
            resp.keep_alive = keep_alive;

            let out = resp.serialize(now);
            // status-line prefix
            let prefix = format!(
                "HTTP/{}.{} {} {}\r\n",
                version.major,
                version.minor,
                status,
                reason_phrase(status)
            );
            assert!(
                out.starts_with(prefix.as_bytes()),
                "状态行不符: {:?} 期望 {:?}",
                String::from_utf8_lossy(&out[..out.len().min(40)]),
                prefix
            );
            // Server header (product name)
            assert!(out.windows(7).any(|w| w == &b"Server:"[..]), "缺 Server 头");
            // Content-Length: body non-empty and not explicitly set → auto-filled
            let manual_cl = resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("content-length"));
            if !body.is_empty() && !manual_cl {
                let expect = format!("Content-Length: {}\r\n", body.len());
                assert!(
                    out.windows(expect.len()).any(|w| w == expect.as_bytes()),
                    "缺自动 Content-Length: {}",
                    expect
                );
            }
            // Connection header
            let expect_conn = if keep_alive {
                b"Connection: keep-alive".to_vec()
            } else {
                b"Connection: close".to_vec()
            };
            assert!(
                out.windows(expect_conn.len())
                    .any(|w| w == expect_conn.as_slice()),
                "Connection 头不符: {:?}",
                String::from_utf8_lossy(&out)
            );
        }
    }
}

#[test]
fn fuzz_response_manual_cl_and_error_pages() {
    // explicit Content-Length → not auto-overridden
    let resp = HttpResponse::new(HttpVersion::HTTP_1_1, 200)
        .with_header("Content-Length", "999")
        .with_body(b"12345".to_vec());
    let out = resp.serialize(1_700_000_000);
    let s = String::from_utf8_lossy(&out);
    assert!(s.contains("Content-Length: 999"), "{}", s);
    assert!(!s.contains("Content-Length: 5\r"), "{}", s);

    // error_page for all 4xx/5xx → serializable and the status line contains the code
    for status in 400u16..=599 {
        let resp = error_page(HttpVersion::HTTP_1_1, status, true);
        let out = resp.serialize(1_700_000_000);
        assert!(
            out.starts_with(format!("HTTP/1.1 {} ", status).as_bytes()),
            "error_page {} 状态行不符",
            status
        );
    }
}

#[test]
fn fuzz_reason_phrase_all_u16() {
    for s in 0u16..=u16::MAX {
        let p = reason_phrase(s);
        assert!(!p.is_empty());
    }
    assert_eq!(reason_phrase(200), "OK");
    assert_eq!(reason_phrase(0), "Unknown");
}

// ---------------------------------------------------------------------------
// access_log
// ---------------------------------------------------------------------------

#[test]
fn fuzz_access_log_format() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let secs = if rng.below(8) == 0 {
                rng.next_u64() // including extremes
            } else {
                rng.next_u64() % 5_000_000_000
            };
            let status = rng.below(600) as u16;
            let bytes = rng.below(1000);
            let referer_s = rand_str(&mut rng, 30);
            let ua_s = rand_str(&mut rng, 40);
            let referer = if rng.below(4) == 0 {
                None
            } else {
                Some(referer_s.as_str())
            };
            let ua = if rng.below(4) == 0 {
                None
            } else {
                Some(ua_s.as_str())
            };
            let addr = rand_str(&mut rng, 15);
            let request = rand_str(&mut rng, 30);

            // format_time_local does not crash + shape (incl. the " +0000" zone suffix)
            let t = format_time_local(secs);
            assert!(t.ends_with(" +0000"), "time_local 形态: {}", t);

            // format_combined == manual concatenation (property)
            let fields = LogFields {
                remote_addr: &addr,
                time_secs: secs,
                request: &request,
                method: "", // unused by format_combined (fuzz only verifies the combined shape)
                uri: "",
                status,
                body_bytes_sent: bytes,
                referer,
                user_agent: ua,
            };
            let line = format_combined(&fields);
            let expect = format!(
                "{} - - [{}] \"{}\" {} {} \"{}\" \"{}\"",
                addr,
                t,
                request,
                status,
                bytes,
                referer.unwrap_or("-"),
                ua.unwrap_or("-")
            );
            assert_eq!(line, expect, "combined 格式不一致");
        }
    }
}

// ---------------------------------------------------------------------------
// proxy
// ---------------------------------------------------------------------------

const ALL_METHODS: [Method; 16] = [
    Method::Get,
    Method::Put,
    Method::Post,
    Method::Head,
    Method::Copy,
    Method::Move,
    Method::Lock,
    Method::Mkcol,
    Method::Patch,
    Method::Trace,
    Method::Delete,
    Method::Unlock,
    Method::Options,
    Method::Connect,
    Method::Propfind,
    Method::Proppatch,
];

/// Mirrors EXCLUDED_REQUEST_HEADERS (proxy.rs).
const EXCLUDED: [&str; 8] = [
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "te",
    "keep-alive",
    "expect",
    "upgrade",
];

#[test]
fn fuzz_proxy_build_request() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let method = *rng.pick(&ALL_METHODS);
            let uri: Vec<u8> = {
                let mut u = vec![b'/'];
                u.extend(
                    rand_bytes(&mut rng, 20)
                        .into_iter()
                        .map(|b| 0x20 + b % 0x60),
                );
                u
            };
            let args = match rng.below(3) {
                0 => None,
                1 => Some(rand_bytes(&mut rng, 15)),
                _ => Some(Vec::new()),
            };
            let n = rng.below(6);
            let headers: Vec<ParsedHeader> = (0..n)
                .map(|_| {
                    let name = if rng.below(2) == 0 {
                        rng.pick(&EXCLUDED).as_bytes().to_vec()
                    } else {
                        rand_bytes(&mut rng, 10)
                            .into_iter()
                            .map(|b| b.to_ascii_lowercase())
                            .collect()
                    };
                    ParsedHeader {
                        name,
                        value: rand_bytes(&mut rng, 20),
                        invalid: rng.below(4) == 0,
                    }
                })
                .collect();
            let proxy_host = rand_str(&mut rng, 20);
            let body = rand_bytes(&mut rng, 50);
            let keepalive = rng.below(2) == 0;

            let out = build_proxy_request(
                method,
                &uri,
                args.as_deref(),
                &headers,
                &proxy_host,
                &body,
                keepalive,
            );

            // request-line prefix
            let prefix = format!("{} ", method.as_str());
            assert!(out.starts_with(prefix.as_bytes()), "前缀不符: {:?}", out);
            // Host header
            let host_line = format!("Host: {}\r\n", proxy_host);
            assert!(
                out.windows(host_line.len())
                    .any(|w| w == host_line.as_bytes()),
                "Host 头不符"
            );
            // Connection header (keepalive semantics)
            let conn = keep_alive_str(keepalive);
            assert!(
                out.windows(conn.len()).any(|w| w == conn),
                "Connection 头不符"
            );
            // Content-Length: only when the body is non-empty
            if !body.is_empty() {
                let cl = format!("Content-Length: {}\r\n", body.len());
                assert!(out.windows(cl.len()).any(|w| w == cl.as_bytes()), "缺 CL");
            }
            // body trailer
            assert!(out.ends_with(&body), "body 未尾随");
            // excluded headers not forwarded (an empty value may coincidentally produce "name: \r\n" — only check non-empty values)
            for h in &headers {
                if h.invalid || h.value.is_empty() {
                    continue;
                }
                let name = String::from_utf8_lossy(&h.name).to_lowercase();
                if !EXCLUDED.contains(&name.as_str()) {
                    continue;
                }
                let needle: Vec<u8> =
                    [name.as_bytes().to_vec(), vec![b':', b' '], h.value.clone()].concat();
                assert!(
                    !out.windows(needle.len()).any(|w| w == needle.as_slice()),
                    "排除头被转发: {:?} ← {:?}",
                    needle,
                    out
                );
            }
        }
    }
}

fn keep_alive_str(ka: bool) -> &'static [u8] {
    if ka {
        b"Connection: keep-alive\r\n"
    } else {
        b"Connection: close\r\n"
    }
}

#[test]
fn fuzz_proxy_body_framing() {
    // decision matrix (cf. RFC 7230 + nginx header_only)
    let h = |name: &[u8], value: &[u8]| ParsedHeader {
        name: name.to_vec(),
        value: value.to_vec(),
        invalid: false,
    };
    assert_eq!(body_framing(Method::Head, 200, &[]), BodyFraming::None);
    assert_eq!(body_framing(Method::Get, 100, &[]), BodyFraming::None);
    assert_eq!(body_framing(Method::Get, 199, &[]), BodyFraming::None);
    assert_eq!(body_framing(Method::Get, 204, &[]), BodyFraming::None);
    assert_eq!(body_framing(Method::Get, 304, &[]), BodyFraming::None);
    assert_eq!(
        body_framing(Method::Get, 200, &[h(b"transfer-encoding", b"chunked")]),
        BodyFraming::Chunked
    );
    assert_eq!(
        body_framing(Method::Get, 200, &[h(b"content-length", b"42")]),
        BodyFraming::Length(42)
    );
    assert_eq!(
        body_framing(Method::Get, 200, &[h(b"content-length", b" 42 ")]),
        BodyFraming::Length(42)
    );
    // TE beats CL (cf. RFC)
    assert_eq!(
        body_framing(
            Method::Get,
            200,
            &[
                h(b"content-length", b"42"),
                h(b"transfer-encoding", b"chunked"),
            ]
        ),
        BodyFraming::Chunked
    );
    // illegal CL digits → UntilClose
    assert_eq!(
        body_framing(Method::Get, 200, &[h(b"content-length", b"abc")]),
        BodyFraming::UntilClose
    );
    assert_eq!(body_framing(Method::Get, 200, &[]), BodyFraming::UntilClose);

    // random combinations → no crash
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let method = *rng.pick(&ALL_METHODS);
            let status = rng.below(600) as u16;
            let headers: Vec<ParsedHeader> = (0..rng.below(4))
                .map(|_| h(&rand_bytes(&mut rng, 8), &rand_bytes(&mut rng, 8)))
                .collect();
            let _ = body_framing(method, status, &headers);
        }
    }
}

#[test]
fn fuzz_proxy_filter_and_host() {
    // hidden headers (cf. hide_headers + hop-by-hop) and invalid filtering
    let hidden: &[&str] = &[
        "date",
        "server",
        "x-pad",
        "x-accel-expires",
        "x-accel-redirect",
        "connection",
    ];
    {
        // fixed header set (no randomness): hidden headers + normal headers + invalid headers
        for _ in 0..64 {
            let mut headers: Vec<ParsedHeader> = hidden
                .iter()
                .map(|n| ParsedHeader {
                    name: n.as_bytes().to_vec(),
                    value: b"v".to_vec(),
                    invalid: false,
                })
                .collect();
            headers.push(ParsedHeader {
                name: b"x-keep".to_vec(),
                value: b"yes".to_vec(),
                invalid: false,
            });
            headers.push(ParsedHeader {
                name: b"x-invalid".to_vec(),
                value: b"no".to_vec(),
                invalid: true,
            });
            let filtered = filter_response_headers(&headers);
            for (name, _) in &filtered {
                assert!(!hidden.contains(&name.as_str()), "隐藏头泄漏: {}", name);
                assert_ne!(name, "x-invalid", "invalid 头泄漏");
            }
            assert!(
                filtered.iter().any(|(n, v)| n == "x-keep" && v == "yes"),
                "正常头丢失: {:?}",
                filtered
            );
        }
    }

    // proxy_host_header port rule
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..256 {
            let host = rand_str(&mut rng, 15);
            let port = if rng.below(4) == 0 {
                80
            } else {
                1 + rng.below(65_534) as u16
            };
            let got = proxy_host_header(&host, port);
            if port == 80 {
                assert_eq!(got, host);
            } else {
                assert_eq!(got, format!("{}:{}", host, port));
            }
        }
    }
}

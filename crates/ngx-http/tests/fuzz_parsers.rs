//! Fuzz tests for the ngx-http parsing layer (stable Rust, no
//! libFuzzer dependency).
//!
//! Deterministic PRNG (xorshift64*) + structured generators cover:
//!
//! - [`RequestLineParser`] / [`HeadersParser`] / [`RequestParser`]:
//!   random bytes, random chunking, byte-at-a-time feeding — no
//!   crashes; defensive errors after terminal states; over-long
//!   lines (MAX_HEADER_LINE+1) rejected gracefully; valid-request
//!   property regressions
//! - [`uri::normalize`]: random bytes + content-derived flags —
//!   path structure invariants (no fragment, no `.`/`..` segments,
//!   no `//`)
//! - [`chunked::decode_chunked`]: random data never crashes; random
//!   valid encodings round-trip
//! - [`parse_status_line`]: random data never crashes; valid status
//!   line property regressions
//!
//! Fixed seeds → reproducible; failures carry the seed and input
//! slice.

use ngx_http::parse::{
    FeedResult, HeaderError, HeadersFeed, HeadersParser, Method, ParsedHeader, RequestFeed,
    RequestLineParser, RequestParser, UriFlags, MAX_HEADER_LINE,
};
use ngx_http::{chunked, parse, uri};

// ---------------------------------------------------------------------------
// deterministic PRNG (isomorphic with the ngx-conf fuzz)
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
    fn pick<'a>(&mut self, items: &'a [&'a [u8]]) -> &'a [u8] {
        items[self.below(items.len())]
    }
}

const SEEDS: [u64; 4] = [1, 0xDEAD_BEEF_CAFE_BABE, 42, 0xFFFF_FFFF_FFFF_FFFF];

fn rand_bytes(rng: &mut Rng, max_len: usize) -> Vec<u8> {
    let len = rng.below(max_len + 1);
    (0..len).map(|_| rng.byte()).collect()
}

// ---------------------------------------------------------------------------
// request-line parser
// ---------------------------------------------------------------------------

/// Feed data (randomly chunked or in one shot); returns the terminal
/// result and total bytes consumed.
fn feed_line(
    p: &mut RequestLineParser,
    data: &[u8],
    rng: &mut Rng,
    chunked_feed: bool,
) -> (FeedResult, usize) {
    let mut consumed = 0usize;
    if chunked_feed {
        let mut rest = data;
        while !rest.is_empty() {
            let n = 1 + rng.below(rest.len().min(17));
            let (res, c) = p.feed_progress(&rest[..n]);
            consumed += c;
            rest = &rest[c.min(n)..];
            if !matches!(res, FeedResult::NeedMore) {
                return (res, consumed);
            }
            if c == 0 {
                // defensive: exit when the parser makes no progress, avoiding an infinite loop
                return (FeedResult::NeedMore, consumed);
            }
        }
        return (FeedResult::NeedMore, consumed);
    }
    let (res, c) = p.feed_progress(data);
    (res, c)
}

#[test]
fn fuzz_request_line_random_bytes() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for iter in 0..1024 {
            let data = rand_bytes(&mut rng, 200);
            // interleave structural characters to raise the probability of reaching terminal states
            let mut data = data;
            if iter % 3 == 0 {
                data.extend_from_slice(b"GET /a HTTP/1.1\r\n");
            }
            let mut p = RequestLineParser::new();
            let chunked_feed = iter % 2 == 0;
            let snapshot = data.clone();
            let (res, consumed) = feed_line(&mut p, &data, &mut rng, chunked_feed);
            assert!(
                consumed <= snapshot.len(),
                "消费数越界: {} > {}",
                consumed,
                snapshot.len()
            );
            match res {
                FeedResult::Complete(line) => {
                    // structural invariants: uri has no whitespace/control chars/'?'/'#'? ('#' is legal —
                    // fragments are handled by the normalization layer; but whitespace and CRLF are always illegal)
                    for &b in &line.uri {
                        assert!(
                            b >= 0x20 && b != b'?' && b != b'\r' && b != b'\n',
                            "uri 含非法字节 {:#x}: {:?}",
                            b,
                            String::from_utf8_lossy(&line.uri)
                        );
                    }
                    assert!(!line.uri.is_empty(), "uri 为空");
                    if let Some(args) = &line.args {
                        for &b in args {
                            assert!(b >= 0x20 && b != b'\r' && b != b'\n');
                        }
                    }
                    // post-terminal defense: continued feeding must report InvalidRequest (documented semantics)
                    let after = p.feed(b"X");
                    assert!(
                        matches!(after, FeedResult::Error(parse::ParseError::InvalidRequest)),
                        "终态后喂入未防御: {:?}",
                        after
                    );
                }
                FeedResult::Error(_) => {}
                FeedResult::NeedMore => {}
            }
        }
    }
}

#[test]
fn fuzz_request_line_valid_property() {
    // property regression: any legal combination "METHOD uri[?args] HTTP/x.y CRLF" → Complete
    // with consistent fields; byte-by-byte feeding agrees with one-shot feeding.
    let methods: Vec<(&str, Method)> = vec![
        ("GET", Method::Get),
        ("POST", Method::Post),
        ("HEAD", Method::Head),
        ("PUT", Method::Put),
        ("DELETE", Method::Delete),
        ("OPTIONS", Method::Options),
        ("PATCH", Method::Patch),
        ("TRACE", Method::Trace),
    ];
    let uris: Vec<&[u8]> = vec![
        b"/",
        b"/a",
        b"/a/b",
        b"/index.html",
        b"/a%20b",
        b"/a.b",
        b"/a#frag",
        b"//",
        b"/./x",
        b"/../x",
        b"/a+b",
        b"/a/b/c/d/e/f",
    ];
    // note: HTTP/2.0+ is not in the "legal" set — after the vendor sw_first_major_digit,
    // major > 1 → INVALID_VERSION (process_request_line maps it to 505),
    // this parser rejects with InvalidVersion (→ 505 mapping); see the dedicated assertion.
    // HTTP/0.9 is legal only in the "no version string" form (an explicit "HTTP/0.9" is rejected by the vendor:
    // sw_first_major_digit accepts only '1'-'9'); see fuzz_request_line_http09_forms.
    let versions = [(1u8, 1u8), (1, 0)];

    for (mname, method) in &methods {
        for uri_bytes in &uris {
            for args in [None, Some(&b"a=1&b=2"[..]), Some(&b""[..])] {
                for (maj, min) in &versions {
                    let mut line = format!("{} {}", mname, String::from_utf8_lossy(uri_bytes));
                    if let Some(a) = args {
                        line.push('?');
                        line.push_str(&String::from_utf8_lossy(a));
                    }
                    line.push_str(&format!(" HTTP/{}.{}\r\n", maj, min));

                    let mut p = RequestLineParser::new();
                    let res = p.feed(line.as_bytes());
                    let res_dbg = format!("{:?}", res);
                    let FeedResult::Complete(got) = res else {
                        panic!("合法请求行未 Complete: {} ← {:?}", res_dbg, line);
                    };
                    assert_eq!(&got.method, method, "方法不匹配: {}", line);
                    assert_eq!(got.uri.as_slice(), *uri_bytes, "uri 不匹配: {}", line);
                    assert_eq!(
                        got.args.as_deref(),
                        args,
                        "args 不匹配: {} → {:?}",
                        line,
                        got.args
                    );
                    assert_eq!(got.version.major, *maj);
                    assert_eq!(got.version.minor, *min);

                    // byte-by-byte feeding → identical results
                    let mut p2 = RequestLineParser::new();
                    let mut res2 = FeedResult::NeedMore;
                    for &b in line.as_bytes() {
                        res2 = p2.feed(&[b]);
                        if !matches!(res2, FeedResult::NeedMore) {
                            break;
                        }
                    }
                    assert_eq!(
                        format!("{:?}", res2),
                        res_dbg,
                        "逐字节与一次性结果不一致: {}",
                        line
                    );
                }
            }
        }
    }
}

#[test]
fn fuzz_request_line_too_long() {
    // over-long line (no newline) → graceful TooLongLine rejection (cf. the nginx 414/494).
    // a legal prefix is required: the vendor sw_start validates [A-Z_-] at the first char;
    // a lowercase 'a' start hits InvalidMethod at the first byte (cf. ngx_http_parse.c sw_start),
    // never reaching the length check — both error paths are verified separately.
    let mut p = RequestLineParser::new();
    let mut data = b"GET /".to_vec();
    data.extend(std::iter::repeat_n(b'a', MAX_HEADER_LINE + 16));
    let res = p.feed(&data);
    assert!(
        matches!(res, FeedResult::Error(parse::ParseError::TooLongLine)),
        "超长行未拒绝: {:?}",
        res
    );

    // illegal first char (cf. the vendor: (ch < 'A' || ch > 'Z') && ch != '_' && ch != '-'
    //    → NGX_HTTP_PARSE_INVALID_METHOD)
    let mut p2 = RequestLineParser::new();
    let res2 = p2.feed(b"get /a HTTP/1.1\r\n");
    assert!(
        matches!(res2, FeedResult::Error(parse::ParseError::InvalidMethod)),
        "小写方法未拒绝: {:?}",
        res2
    );
    // '_'/'-' starts legally enter the method state (cf. the same vendor branch)
    let mut p3 = RequestLineParser::new();
    let res3 = p3.feed(b"_XMETHOD /a HTTP/1.1\r\n");
    assert!(
        matches!(res3, FeedResult::Error(parse::ParseError::InvalidMethod)),
        "非注册方法应最终 InvalidMethod（长度/名字校验）: {:?}",
        res3
    );
}

#[test]
fn fuzz_request_line_flags_consistency() {
    // UriFlags derivation consistency: '%' present → quoted; '+' present → plus
    let uris: Vec<&[u8]> = vec![b"/plain", b"/p%41th", b"/a+b", b"/x.y#f", b"/a%2Fb.c"];
    for uri_bytes in uris {
        let line = format!("GET {} HTTP/1.1\r\n", String::from_utf8_lossy(uri_bytes));
        let mut p = RequestLineParser::new();
        let FeedResult::Complete(rl) = p.feed(line.as_bytes()) else {
            panic!("未 Complete: {}", line);
        };
        assert_eq!(
            rl.uri_flags.quoted,
            uri_bytes.contains(&b'%'),
            "quoted 标志与内容不一致: {:?}",
            uri_bytes
        );
        assert_eq!(
            rl.uri_flags.plus,
            uri_bytes.contains(&b'+'),
            "plus 标志与内容不一致: {:?}",
            uri_bytes
        );
    }
}

// ---------------------------------------------------------------------------
// header parser
// ---------------------------------------------------------------------------

#[test]
fn fuzz_headers_random_bytes() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..1024 {
            let data = rand_bytes(&mut rng, 300);
            let mut data = data;
            if rng.below(3) == 0 {
                data.extend_from_slice(b"Host: example.com\r\n\r\n");
            }
            let snapshot = data.clone();
            let mut p = HeadersParser::new();
            // random chunked feeding
            let mut rest = data.as_slice();
            let mut total = 0usize;
            while !rest.is_empty() {
                let n = 1 + rng.below(rest.len().min(13));
                let feed = p.feed_progress(&rest[..n]);
                let (res, c) = feed;
                total += c;
                rest = &rest[c.min(n)..];
                match res {
                    HeadersFeed::Progress { headers, done } => {
                        for h in &headers {
                            check_header_invariants(h, &snapshot);
                        }
                        if done {
                            break;
                        }
                    }
                    HeadersFeed::Error(_) => break,
                    HeadersFeed::NeedMore => {
                        if c == 0 && n > 0 {
                            // no progress and no error → defensive exit to avoid an infinite loop
                            break;
                        }
                    }
                }
            }
            assert!(total <= snapshot.len());
        }
    }
}

fn check_header_invariants(h: &ParsedHeader, input: &[u8]) {
    // value leading/trailing spaces are trimmed (cf. the vendor sw_space_after_value handling only ' ';
    // tabs and other whitespace are kept)
    let v = &h.value;
    let trimmed = trim_spaces(v);
    assert_eq!(v, trimmed, "header 值未 trim 空格: {:?}", v);
    // name lowercasing (cf. the lowcase table)
    let name = &h.name;
    assert!(
        name.iter().all(|b| !b.is_ascii_uppercase()),
        "header 名未小写: {:?}",
        String::from_utf8_lossy(name)
    );
    let _ = input;
}

fn trim_spaces(b: &[u8]) -> &[u8] {
    let mut s = b;
    while s.first() == Some(&b' ') {
        s = &s[1..];
    }
    let mut e = s.len();
    while e > 0 && s[e - 1] == b' ' {
        e -= 1;
    }
    &s[..e]
}

/// A valid header-block case: (input bytes, expected [(name, value)]).
type HeaderCase<'a> = (&'a [u8], Vec<(&'a str, &'a str)>);

#[test]
fn fuzz_headers_valid_property() {
    // property regression: a legal header block → done + lowercased name + value space trim (tab kept —
    // cf. the vendor sw_value/sw_space_after_value handling only ' ')
    let cases: Vec<HeaderCase<'_>> = vec![
        (b"Host: example.com\r\n\r\n", vec![("host", "example.com")]),
        (
            b"X-Test: v v\r\nX-Test2:\r\n\r\n",
            vec![("x-test", "v v"), ("x-test2", "")],
        ),
        (b"X-T: a\tb  \r\n\r\n", vec![("x-t", "a\tb")]),
    ];
    for (input, expected) in cases {
        let mut p = HeadersParser::new();
        let res = p.feed(input);
        match res {
            HeadersFeed::Progress { headers, done } => {
                assert!(done, "未 done: {:?}", input);
                assert_eq!(headers.len(), expected.len(), "{:?}", input);
                for (h, (name, value)) in headers.iter().zip(expected) {
                    assert_eq!(h.name, name.as_bytes(), "{:?} ← {:?}", h.name, input);
                    assert_eq!(h.value, value.as_bytes(), "{:?} ← {:?}", h.value, input);
                }
            }
            other => panic!("意外结果 {:?} ← {:?}", other, input),
        }
    }
}

#[test]
fn fuzz_headers_leading_space_invalid() {
    // leading space at line start → INVALID_HEADER (cf. the vendor sw_start default branch:
    //    ch <= 0x20 → NGX_HTTP_PARSE_INVALID_HEADER)
    let mut p = HeadersParser::new();
    let res = p.feed(b"  Leading: value\r\n\r\n");
    assert!(
        matches!(res, HeadersFeed::Error(HeaderError::InvalidHeader)),
        "行首空格未拒绝: {:?}",
        res
    );
}

#[test]
fn fuzz_request_line_http2_version_rejected() {
    // HTTP/2.0+ → InvalidVersion (the http layer maps it to 505 — cf. the vendor
    // ngx_http_process_request_line NGX_HTTP_VERSION_NOT_SUPPORTED)
    let mut p = RequestLineParser::new();
    let res = p.feed(b"GET / HTTP/2.0\r\n");
    assert!(
        matches!(res, FeedResult::Error(parse::ParseError::InvalidVersion)),
        "HTTP/2.0 未拒绝: {:?}",
        res
    );
}

#[test]
fn fuzz_request_line_http09_forms() {
    // three HTTP/0.9 forms (cf. the vendor):
    // 1. no version string "GET /a\r\n" → Complete version 0.9
    let mut p = RequestLineParser::new();
    let res = p.feed(b"GET /a\r\n");
    let FeedResult::Complete(rl) = res else {
        panic!("无版本串请求行未 Complete: {:?}", res);
    };
    assert!(rl.version.is_09(), "应为 0.9: {:?}", rl.version);
    assert_eq!(rl.uri, b"/a");
    assert_eq!(rl.args, None);

    // 2. no version string + non-GET → InvalidMethod (cf. INVALID_09_METHOD)
    let mut p2 = RequestLineParser::new();
    let res2 = p2.feed(b"POST /a\r\n");
    assert!(
        matches!(res2, FeedResult::Error(parse::ParseError::InvalidMethod)),
        "0.9 非 GET 未拒绝: {:?}",
        res2
    );

    // 3. explicit "HTTP/0.9" → InvalidRequest (cf. sw_first_major_digit
    //    accepting only '1'-'9'; '0' → NGX_HTTP_PARSE_INVALID_REQUEST)
    let mut p3 = RequestLineParser::new();
    let res3 = p3.feed(b"GET /a HTTP/0.9\r\n");
    assert!(
        matches!(res3, FeedResult::Error(parse::ParseError::InvalidRequest)),
        "显式 HTTP/0.9 应拒绝: {:?}",
        res3
    );
}

// ---------------------------------------------------------------------------
// composite request parser
// ---------------------------------------------------------------------------

#[test]
fn fuzz_request_parser_random() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..1024 {
            let data = rand_bytes(&mut rng, 400);
            let mut p = RequestParser::new();
            let mut rest = data.as_slice();
            let mut guard = 0;
            while guard < 64 {
                guard += 1;
                if rest.is_empty() {
                    break;
                }
                let n = 1 + rng.below(rest.len().min(21));
                let (res, c) = p.feed_progress(&rest[..n]);
                match res {
                    RequestFeed::Done(req) => {
                        // Done invariant: headers already filtered of invalid
                        for h in &req.headers {
                            assert!(!h.invalid, "Done 请求含 invalid 头");
                        }
                        break;
                    }
                    RequestFeed::Err(_) => break,
                    RequestFeed::NeedMore => {
                        if rest.is_empty() {
                            break;
                        }
                        rest = &rest[c.min(n)..];
                        if c == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn fuzz_request_parser_valid() {
    let mut p = RequestParser::new();
    let res = p.feed(b"GET /index.html?x=1 HTTP/1.1\r\nHost: a.example\r\nAccept: */*\r\n\r\n");
    match res {
        RequestFeed::Done(req) => {
            assert_eq!(req.line.method, Method::Get);
            assert_eq!(req.line.uri, b"/index.html");
            assert_eq!(req.line.args.as_deref(), Some(&b"x=1"[..]));
            assert_eq!(req.header("host"), Some(&b"a.example"[..]));
            assert_eq!(req.header("accept"), Some(&b"*/*"[..]));
            assert!(!req.has_duplicate("host"));
        }
        other => panic!("意外: {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// URI normalization
// ---------------------------------------------------------------------------

fn derive_flags(u: &[u8]) -> UriFlags {
    UriFlags {
        complex: u.contains(&b'.') || u.contains(&b'#'),
        quoted: u.contains(&b'%'),
        plus: u.contains(&b'+'),
    }
}

#[test]
fn fuzz_uri_normalize_random() {
    let pool: Vec<&[u8]> = vec![
        b"/",
        b"/a",
        b"/a/b",
        b"/a%20b",
        b"/a%2fb",
        b"/./x",
        b"/../x",
        b"/a/./b/../c",
        b"//",
        b"///a",
        b"/a#frag",
        b"/%23",
        b"/a+b",
        b"/%00",
        b"/..",
        b"/.",
        b"/a%2e%2e/b",
        b"/very/long/path/segments/here",
    ];
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..2048 {
            // pool sampling + random-byte concatenation
            let mut uri: Vec<u8> = rng.pick(&pool).to_vec();
            if rng.below(2) == 0 {
                uri.extend(rand_bytes(&mut rng, 40));
            }
            // flags: derived from content (guaranteeing entry into the processing path) or random
            let flags = if rng.below(4) == 0 {
                UriFlags {
                    complex: rng.below(2) == 0,
                    quoted: rng.below(2) == 0,
                    plus: rng.below(2) == 0,
                }
            } else {
                derive_flags(&uri)
            };
            let processing = flags.complex || flags.quoted;
            let snapshot = uri.clone();
            // Err(NullByte / DotDotOverflow) is a legitimate outcome — not asserted
            if let Ok(out) = uri::normalize(&uri, flags) {
                if !processing {
                    // fast path: borrowed as-is
                    assert_eq!(out.as_ref(), snapshot.as_slice());
                    continue;
                }
                // processing-path structural invariants. The '#' assertion holds only when the input has no '%':
                // a literal '#' truncates, but a '#' decoded from '%23' is kept as data
                // (cf. the nginx goto done reading only a literal '#' — the uri.rs documented semantics)
                if !snapshot.contains(&b'%') {
                    assert!(
                        !out.contains(&b'#'),
                        "fragment 未截断: {:?} ← {:?}",
                        out,
                        snapshot
                    );
                }
                assert!(
                    !out.windows(2).any(|w| w == b"//"),
                    "merge_slashes 失效: {:?} ← {:?}",
                    out,
                    snapshot
                );
                for seg in out.split(|&b| b == b'/') {
                    assert!(
                        seg != b"." && seg != b"..",
                        "折叠失效: {:?} ← {:?}",
                        out,
                        snapshot
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// chunked decoding
// ---------------------------------------------------------------------------

/// Build a valid chunked encoding (all pieces non-empty).
fn encode_chunked(rng: &mut Rng, pieces: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in pieces {
        out.extend_from_slice(format!("{:x}\r\n", p.len()).as_bytes());
        out.extend_from_slice(p);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n");
    if rng.below(2) == 0 {
        out.extend_from_slice(b"x-trailer: v\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

#[test]
fn fuzz_chunked_random() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..1024 {
            let data = rand_bytes(&mut rng, 200);
            let snapshot = data.clone();
            if let Ok((body, consumed)) = chunked::decode_chunked(&data) {
                assert!(
                    consumed <= snapshot.len(),
                    "消费越界: {} > {}",
                    consumed,
                    snapshot.len()
                );
                assert!(consumed > 0 || snapshot.is_empty());
                let _ = body;
            }
        }
    }
}

#[test]
fn fuzz_chunked_roundtrip() {
    // property regression: random legal encoding → decode restores the concatenated body, consumed = full length
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let n_pieces = 1 + rng.below(5);
            let mut pieces = Vec::new();
            let mut expect = Vec::new();
            for _ in 0..n_pieces {
                let len = 1 + rng.below(60);
                let mut p = Vec::new();
                for _ in 0..len {
                    p.push(rng.byte());
                }
                expect.extend_from_slice(&p);
                pieces.push(p);
            }
            let encoded = encode_chunked(&mut rng, &pieces);
            let (body, consumed) = match chunked::decode_chunked(&encoded) {
                Ok(v) => v,
                Err(e) => panic!("合法 chunked 解码失败 {:?}: {:?}", e, encoded),
            };
            assert_eq!(body, expect, "body 不一致");
            assert_eq!(consumed, encoded.len(), "消费数 != 全长");
        }
    }
}

// ---------------------------------------------------------------------------
// status-line parsing
// ---------------------------------------------------------------------------

#[test]
fn fuzz_status_line_random() {
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..1024 {
            let data = rand_bytes(&mut rng, 120);
            let mut data = data;
            if rng.below(3) == 0 {
                data.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
            }
            if let Ok((sl, consumed)) = parse::parse_status_line(&data) {
                assert!(consumed <= data.len(), "消费越界");
                assert!(consumed > 0);
                assert!(sl.version.major <= 9 && sl.version.minor <= 9);
                let _ = sl.text;
            }
        }
    }
}

#[test]
fn fuzz_status_line_valid_property() {
    const REASONS: &[&str] = &[
        "OK",
        "Not Found",
        "Bad Request",
        "Internal Server Error",
        "",
    ];
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..256 {
            let code = 100 + rng.below(500);
            let reason = REASONS[rng.below(REASONS.len())];
            let line = format!("HTTP/1.{} {} {}\r\n", rng.below(2), code, reason);
            let (sl, consumed) = match parse::parse_status_line(line.as_bytes()) {
                Ok(v) => v,
                Err(e) => panic!("合法状态行失败 {:?}: {:?}", e, line),
            };
            assert_eq!(sl.status, code as u16, "{}", line);
            assert_eq!(sl.text, reason.as_bytes(), "{}", line);
            assert_eq!(consumed, line.len(), "{}", line);
        }
    }
}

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
// 确定性 PRNG（与 ngx-conf fuzz 同构）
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
// 请求行解析器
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
                // 防御：解析器无进展时退出，避免死循环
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
            // 掺入结构字符提高到达终态概率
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
                    // 结构不变量：uri 无空白/控制字符/'?'/ '#'?（'#' 合法——
                    // fragment 由归一化层处理；但空白与 CRLF 必定非法）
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
                    // 终态后防御：继续喂入必须报 InvalidRequest（文档语义）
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
    // 属性回归：任意合法组合「METHOD uri[?args] HTTP/x.y CRLF」→ Complete
    // 且字段一致；逐字节喂入与一次性喂入结果一致。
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
    // 注意：HTTP/2.0+ 不在"合法"集——vendor sw_first_major_digit 后
    // major > 1 → INVALID_VERSION（process_request_line 映射 505），
    // 本解析器以 InvalidVersion（→505 映射）拒绝，见专项断言。
    // HTTP/0.9 仅"无版本串"形式合法（显式 "HTTP/0.9" 被 vendor 拒绝：
    // sw_first_major_digit 仅收 '1'-'9'），见 fuzz_request_line_http09_forms。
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

                    // 逐字节喂入 → 一致结果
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
    // 超长行（无换行）→ TooLongLine 优雅拒绝（对照 nginx 414/494）。
    // 须用合法前缀：vendor sw_start 首字符即校验 [A-Z_-]，小写 'a' 开头
    // 在首字节就 InvalidMethod（对照 ngx_http_parse.c sw_start），到不了
    // 长度检查——两种错误路径分别验证。
    let mut p = RequestLineParser::new();
    let mut data = b"GET /".to_vec();
    data.extend(std::iter::repeat_n(b'a', MAX_HEADER_LINE + 16));
    let res = p.feed(&data);
    assert!(
        matches!(res, FeedResult::Error(parse::ParseError::TooLongLine)),
        "超长行未拒绝: {:?}",
        res
    );

    // 首字符非法（对照 vendor：(ch < 'A' || ch > 'Z') && ch != '_' && ch != '-'
    // → NGX_HTTP_PARSE_INVALID_METHOD）
    let mut p2 = RequestLineParser::new();
    let res2 = p2.feed(b"get /a HTTP/1.1\r\n");
    assert!(
        matches!(res2, FeedResult::Error(parse::ParseError::InvalidMethod)),
        "小写方法未拒绝: {:?}",
        res2
    );
    // '_'/'-' 开头合法进入 method 状态（对照 vendor 同分支）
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
    // UriFlags 派生一致性：含 '%' → quoted；含 '+' → plus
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
// 头部解析器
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
            // 随机分片喂入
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
                            // 无进展且未报错 → 防御性退出避免死循环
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
    // 值首尾空格已 trim（对照 vendor sw_space_after_value 仅处理 ' '；
    // tab 等其他空白保留）
    let v = &h.value;
    let trimmed = trim_spaces(v);
    assert_eq!(v, trimmed, "header 值未 trim 空格: {:?}", v);
    // 名字小写化（对照 lowcase 表）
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
    // 属性回归：合法头块 → done + 名字小写 + 值空格 trim（tab 保留——
    // 对照 vendor sw_value/sw_space_after_value 仅处理 ' '）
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
    // 行首空格 → INVALID_HEADER（对照 vendor sw_start default 分支：
    // ch <= 0x20 → NGX_HTTP_PARSE_INVALID_HEADER）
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
    // HTTP/2.0+ → InvalidVersion（http 层映射 505——对照 vendor
    // ngx_http_process_request_line 的 NGX_HTTP_VERSION_NOT_SUPPORTED）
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
    // HTTP/0.9 三形态（对照 vendor）：
    // 1. 无版本串 "GET /a\r\n" → Complete version 0.9
    let mut p = RequestLineParser::new();
    let res = p.feed(b"GET /a\r\n");
    let FeedResult::Complete(rl) = res else {
        panic!("无版本串请求行未 Complete: {:?}", res);
    };
    assert!(rl.version.is_09(), "应为 0.9: {:?}", rl.version);
    assert_eq!(rl.uri, b"/a");
    assert_eq!(rl.args, None);

    // 2. 无版本串 + 非 GET → InvalidMethod（对照 INVALID_09_METHOD）
    let mut p2 = RequestLineParser::new();
    let res2 = p2.feed(b"POST /a\r\n");
    assert!(
        matches!(res2, FeedResult::Error(parse::ParseError::InvalidMethod)),
        "0.9 非 GET 未拒绝: {:?}",
        res2
    );

    // 3. 显式 "HTTP/0.9" → InvalidRequest（对照 sw_first_major_digit
    //    仅收 '1'-'9'，'0' → NGX_HTTP_PARSE_INVALID_REQUEST）
    let mut p3 = RequestLineParser::new();
    let res3 = p3.feed(b"GET /a HTTP/0.9\r\n");
    assert!(
        matches!(res3, FeedResult::Error(parse::ParseError::InvalidRequest)),
        "显式 HTTP/0.9 应拒绝: {:?}",
        res3
    );
}

// ---------------------------------------------------------------------------
// 复合请求解析器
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
                        // Done 不变量：headers 已过滤 invalid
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
// URI 归一化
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
            // 池采样 + 随机字节拼接
            let mut uri: Vec<u8> = rng.pick(&pool).to_vec();
            if rng.below(2) == 0 {
                uri.extend(rand_bytes(&mut rng, 40));
            }
            // flags：内容派生（保证进入处理路径）或随机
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
            // Err(NullByte / DotDotOverflow) 是合法结局，不断言
            if let Ok(out) = uri::normalize(&uri, flags) {
                if !processing {
                    // 快路径：原样借用
                    assert_eq!(out.as_ref(), snapshot.as_slice());
                    continue;
                }
                // 处理路径结构不变量。'#' 断言仅在输入无 '%' 时成立：
                // 字面 '#' 截断，但 '%23' 解码产物 '#' 保留为数据
                // （对照 nginx goto done 只读字面 '#'——uri.rs 文档语义）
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
// chunked 解码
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
    // 属性回归：随机合法编码 → 解码还原拼接 body，消费 = 全长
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
// 状态行解析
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

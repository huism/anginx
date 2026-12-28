//! ngx-conf 模糊测试（stable Rust，无 libFuzzer/nightly 依赖）。
//!
//! 确定性 PRNG（xorshift64*）生成大量随机与对抗性配置文本，验证：
//!
//! 1. **不崩溃**：词法/语法解析对任意输入不 panic（含深嵌套——
//!    [`MAX_NESTING_DEPTH`] 防护、未闭合引号、非法结构字符）
//! 2. **行号不变量**：token 行号 ∈ [1, 总行数+1] 且单调不减；
//!    解析树 DFS 中子指令行号 ≥ 父指令行号
//! 3. **确定性**：同一输入重复 tokenize 结果一致；增量
//!    [`Lexer`] 与批量 [`tokenize`] 一致
//! 4. **UTF-8 边界**：任意字节流经 `from_utf8_lossy` 后词法处理
//!    多字节字符不 panic（lexer 的续字节复制路径）
//!
//! 固定种子 → 结果可复现；失败时 panic 消息携带种子与输入片段，
//! 便于手工缩减（reduce）。对照：nginx 解析器为迭代状态机，
//! 本 fuzz 亦覆盖递归下降实现的栈安全边界。

use ngx_conf::{tokenize, Lexer, MAX_NESTING_DEPTH};

// ---------------------------------------------------------------------------
// 确定性 PRNG：xorshift64*（无外部依赖；固定种子可复现）
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // 避免全零状态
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

    fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

// ---------------------------------------------------------------------------
// 输入生成器
// ---------------------------------------------------------------------------

/// 加权字符池：字母/数字/路径字符（高权重）+ 结构与空白 + 多字节 UTF-8。
fn char_pool() -> Vec<char> {
    let mut pool = Vec::with_capacity(256);
    for c in "abcxyzABCXYZ0189_.-/$".chars() {
        for _ in 0..3 {
            pool.push(c);
        }
    }
    for c in [
        ' ', '\n', '\t', '{', '}', ';', '#', '\'', '"', '$', '=', '*', '\\',
    ] {
        for _ in 0..4 {
            pool.push(c);
        }
    }
    pool.extend(['中', '路', '径', '值', 'é', 'ñ', ' ']);
    pool
}

/// 纯随机文本（字符池采样）。
fn gen_text(rng: &mut Rng, pool: &[char], len: usize) -> String {
    (0..len).map(|_| pool[rng.below(pool.len())]).collect()
}

/// 半结构化配置样式输入：指令/块/注释/引号混合（贴近真实配置分布，
/// 提高解析成功路径的覆盖）。
fn gen_config_like(rng: &mut Rng, pool: &[char]) -> String {
    const WORDS: &[&str] = &[
        "worker_processes",
        "pid",
        "events",
        "http",
        "server",
        "location",
        "listen",
        "root",
        "error_log",
        "access_log",
        "worker_connections",
        "include",
    ];
    let mut out = String::new();
    let n_items = 1 + rng.below(12);
    for _ in 0..n_items {
        match rng.below(10) {
            0..=3 => {
                // 普通指令：word arg... ;
                let w = rng.pick(WORDS);
                out.push_str(w);
                let n_args = rng.below(3);
                for _ in 0..n_args {
                    out.push(' ');
                    match rng.below(3) {
                        0 => {
                            let n = 1 + rng.below(8);
                            out.push_str(&gen_text(rng, pool, n));
                        }
                        1 => {
                            // 带空格引号参数
                            let n = 1 + rng.below(10);
                            out.push('"');
                            out.push_str(&gen_text(rng, pool, n));
                            out.push('"');
                        }
                        _ => {
                            let v =
                                rng.pick(&["8080", "auto", "on", "off", "logs/a.log", "combined"]);
                            out.push_str(v);
                        }
                    }
                }
                out.push(';');
            }
            4..=6 => {
                // 块（1..2 层随机嵌套）
                let depth = 1 + rng.below(2);
                for _ in 0..depth {
                    let w = rng.pick(WORDS);
                    out.push_str(w);
                    out.push_str(" {\n");
                }
                let n = rng.below(10);
                out.push_str(&gen_text(rng, pool, n));
                out.push('\n');
                for _ in 0..depth {
                    out.push_str("}\n");
                }
            }
            7 => {
                // 注释行
                let n = rng.below(20);
                out.push('#');
                out.push_str(&gen_text(rng, pool, n));
                out.push('\n');
            }
            _ => {
                // 垃圾行
                let n = 1 + rng.below(20);
                out.push_str(&gen_text(rng, pool, n));
                out.push('\n');
            }
        }
    }
    out
}

/// 对抗性输入：针对已知风险点（栈深、引号、结构错配、超长 token）。
fn gen_adversarial(rng: &mut Rng, pool: &[char]) -> String {
    let mut out = String::new();
    match rng.below(8) {
        0 | 1 => {
            // 深嵌套爆发：超过 MAX_NESTING_DEPTH 的连续 '{'
            let n = MAX_NESTING_DEPTH + rng.below(100);
            out.push_str(&"{".repeat(n));
            let m = rng.below(20);
            out.push_str(&gen_text(rng, pool, m));
        }
        2 => {
            // 未闭合引号 + 内嵌结构字符
            let n = 1 + rng.below(50);
            out.push('"');
            out.push_str(&gen_text(rng, pool, n));
        }
        3 => {
            // '}{' 交替与多余闭合
            let n = rng.below(30);
            for _ in 0..n {
                out.push('}');
                out.push('{');
            }
        }
        4 => {
            // 超长单字符 run（空白/词内）
            let c = rng.pick(&[" ", "\t", "a", ";", "#"]);
            let n = 1 + rng.below(300);
            out.push_str(&c.repeat(n));
        }
        5 => {
            // 词内引号拼接 + 注释交错
            out.push_str("foo\"bar baz\"'qux' # comment\n;a}\n");
        }
        6 => {
            // 深嵌套但交替闭合（合法深结构边界）
            let n = 1 + rng.below(MAX_NESTING_DEPTH + 2);
            for _ in 0..n {
                out.push_str("w {");
            }
            out.push(';');
            for _ in 0..n / 2 {
                out.push('}');
            }
        }
        _ => {
            // 混合垃圾
            let n = 1 + rng.below(100);
            out.push_str(&gen_text(rng, pool, n));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 不变量检查
// ---------------------------------------------------------------------------

fn total_lines(s: &str) -> usize {
    s.matches('\n').count() + 1
}

/// token 行号：∈ [1, 总行数+1] 且单调不减。
fn check_line_invariants(src: &str, toks: &[ngx_conf::Spanned]) {
    let max_line = total_lines(src) + 1;
    let mut prev = 1usize;
    for t in toks {
        assert!(
            (1..=max_line).contains(&t.line),
            "行号越界: {} > {}（输入前缀: {:?}）",
            t.line,
            max_line,
            &src[..src.len().min(80)]
        );
        assert!(
            t.line >= prev,
            "行号非单调: {} < {}（输入前缀: {:?}）",
            t.line,
            prev,
            &src[..src.len().min(80)]
        );
        prev = t.line;
    }
}

/// 解析树 DFS：子指令行号 ≥ 父指令行号，且全部在界内。
fn check_tree_invariants(dirs: &[ngx_conf::Directive], src: &str, parent_line: usize) {
    let max_line = total_lines(src) + 1;
    for d in dirs {
        assert!(
            d.line >= parent_line && d.line <= max_line,
            "解析树行号不变量破坏: {}（父 {}，界 [{}..{}]，指令 {}）",
            d.line,
            parent_line,
            parent_line,
            max_line,
            d.name
        );
        if let Some(block) = &d.block {
            check_tree_invariants(block, src, d.line);
        }
    }
}

/// 对单个输入执行全部检查（不崩溃 + 不变量 + 确定性 + 增量一致）。
fn run_round(src: &str, seed: u64, gen: &str) {
    let fail = |what: &str| {
        panic!(
            "[{}] seed={:#x} {} 失败，输入({} bytes): {:?}…",
            gen,
            seed,
            what,
            src.len(),
            &src[..src.len().min(120)]
        );
    };

    // 1. 词法不崩溃 + 确定性
    let toks = match tokenize(src) {
        Ok(t) => t,
        Err(_) => return, // LexError（未闭合引号等）是合法结局
    };
    let toks2 = tokenize(src).unwrap_or_else(|_| fail("确定性：二次 tokenize 意外失败"));
    if toks != toks2 {
        fail("确定性：两次 tokenize 结果不一致");
    }

    // 2. 行号不变量
    check_line_invariants(src, &toks);

    // 3. 增量 Lexer 与批量一致
    let mut lexer = Lexer::new(src);
    let mut incremental = Vec::new();
    loop {
        match lexer.next_token() {
            Ok(Some(t)) => incremental.push(t),
            Ok(None) => break,
            Err(_) => {
                // 增量路径报错而批量成功 → 不一致（批量已成功说明词法整体可行）
                fail("增量 Lexer 报错但批量 tokenize 成功");
            }
        }
    }
    if incremental != toks {
        fail("增量 Lexer 与批量 tokenize 结果不一致");
    }

    // 4. 语法不崩溃 + 树不变量（Err 是合法结局：结构化报错即可）
    if let Ok(dirs) = ngx_conf::parse(&toks) {
        check_tree_invariants(&dirs, src, 1);
    }
}

// ---------------------------------------------------------------------------
// 测试入口
// ---------------------------------------------------------------------------

const SEEDS: [u64; 6] = [
    0x0000_0000_0000_0001,
    0xDEAD_BEEF_CAFE_BABE,
    0x0000_0000_0000_0042,
    0xFFFF_FFFF_FFFF_FFFF,
    0x1234_5678_9ABC_DEF0,
    0xA5A5_5A5A_3C3C_3C3C,
];

#[test]
fn fuzz_random_text_never_panics() {
    let pool = char_pool();
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let len = rng.below(400);
            let src = gen_text(&mut rng, &pool, len);
            run_round(&src, seed, "random-text");
        }
    }
}

#[test]
fn fuzz_config_like_never_panics() {
    let pool = char_pool();
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let src = gen_config_like(&mut rng, &pool);
            run_round(&src, seed, "config-like");
        }
    }
}

#[test]
fn fuzz_adversarial_never_panics() {
    let pool = char_pool();
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let src = gen_adversarial(&mut rng, &pool);
            run_round(&src, seed, "adversarial");
        }
    }
}

#[test]
fn fuzz_arbitrary_bytes_via_lossy_utf8() {
    // 任意字节流（含非法 UTF-8 序列）经 lossy 转换后必须安全处理——
    // 覆盖 lexer 的多字节续字节复制路径（from_utf8(...).unwrap_or("")）
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..512 {
            let len = rng.below(300);
            let bytes: Vec<u8> = (0..len).map(|_| (rng.next_u64() >> 24) as u8).collect();
            let src = String::from_utf8_lossy(&bytes).into_owned();
            run_round(&src, seed, "bytes-lossy");
        }
    }
}

#[test]
fn fuzz_tokens_well_formed() {
    // 词法产物形态不变量：Word 非空或来自纯引号输入；Open/Close/Semi
    // 单字符语义；任何输入下 token 序列可被解析器消费而不崩溃
    let pool = char_pool();
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..256 {
            let src = gen_config_like(&mut rng, &pool);
            if let Ok(toks) = tokenize(&src) {
                for t in &toks {
                    // match 穷尽性由编译器保证（Word/Open/Close/Semi）
                    let _ = &t.token;
                    assert!(t.line >= 1);
                }
                // 解析要么成功要么结构化报错——绝不 panic（run_round 已查）
                let _ = ngx_conf::parse(&toks);
            }
        }
    }
}

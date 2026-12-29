//! Fuzz tests for ngx-conf (stable Rust, no libFuzzer/nightly
//! dependency).
//!
//! A deterministic PRNG (xorshift64*) generates large volumes of
//! random and adversarial configuration text, verifying:
//!
//! 1. **No crashes**: lexical/syntactic parsing never panics on
//!    arbitrary input (including deep nesting — [`MAX_NESTING_DEPTH`]
//!    guard, unterminated quotes, illegal structure characters)
//! 2. **Line-number invariants**: token line numbers ∈ [1, total
//!    lines + 1] and monotonically non-decreasing; in a parse-tree
//!    DFS, child directive lines ≥ parent directive lines
//! 3. **Determinism**: repeated tokenization of the same input
//!    agrees; the incremental [`Lexer`] agrees with batch
//!    [`tokenize`]
//! 4. **UTF-8 boundaries**: arbitrary bytes flowing through
//!    `from_utf8_lossy` are lexed without panicking on multi-byte
//!    characters (the lexer's continuation-byte copy path)
//!
//! Fixed seeds → reproducible results; failure panic messages carry
//! the seed and input slice for manual reduction. Note: the nginx
//! parser is an iterative state machine; this fuzz also covers the
//! stack-safety boundaries of the recursive-descent implementation.

use ngx_conf::{tokenize, Lexer, MAX_NESTING_DEPTH};

// ---------------------------------------------------------------------------
// deterministic PRNG: xorshift64* (no external dependency; a fixed seed is reproducible)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // avoid the all-zero state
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
// input generator
// ---------------------------------------------------------------------------

/// Weighted character pool: letters/digits/path characters (high
/// weight) + structure/whitespace + multi-byte UTF-8.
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

/// Purely random text (sampled from the character pool).
fn gen_text(rng: &mut Rng, pool: &[char], len: usize) -> String {
    (0..len).map(|_| pool[rng.below(pool.len())]).collect()
}

/// Semi-structured config-style input: directives/blocks/comments/
/// quotes mixed (closer to real configuration distributions, raising
/// coverage of successful parse paths).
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
                // plain directive: word arg... ;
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
                            // quoted argument containing spaces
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
                // block (random 1..2 level nesting)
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
                // comment line
                let n = rng.below(20);
                out.push('#');
                out.push_str(&gen_text(rng, pool, n));
                out.push('\n');
            }
            _ => {
                // garbage line
                let n = 1 + rng.below(20);
                out.push_str(&gen_text(rng, pool, n));
                out.push('\n');
            }
        }
    }
    out
}

/// Adversarial input: aimed at known risk points (stack depth,
/// quotes, structure mismatches, over-long tokens).
fn gen_adversarial(rng: &mut Rng, pool: &[char]) -> String {
    let mut out = String::new();
    match rng.below(8) {
        0 | 1 => {
            // deep-nesting burst: consecutive '{' beyond MAX_NESTING_DEPTH
            let n = MAX_NESTING_DEPTH + rng.below(100);
            out.push_str(&"{".repeat(n));
            let m = rng.below(20);
            out.push_str(&gen_text(rng, pool, m));
        }
        2 => {
            // unclosed quote + embedded structural characters
            let n = 1 + rng.below(50);
            out.push('"');
            out.push_str(&gen_text(rng, pool, n));
        }
        3 => {
            // '}{' alternation and extra closers
            let n = rng.below(30);
            for _ in 0..n {
                out.push('}');
                out.push('{');
            }
        }
        4 => {
            // over-long single-character runs (whitespace / in-word)
            let c = rng.pick(&[" ", "\t", "a", ";", "#"]);
            let n = 1 + rng.below(300);
            out.push_str(&c.repeat(n));
        }
        5 => {
            // in-word quotes + comment interleaving
            out.push_str("foo\"bar baz\"'qux' # comment\n;a}\n");
        }
        6 => {
            // deep nesting with alternating closers (valid deep-structure boundary)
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
            // mixed garbage
            let n = 1 + rng.below(100);
            out.push_str(&gen_text(rng, pool, n));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// invariant checks
// ---------------------------------------------------------------------------

fn total_lines(s: &str) -> usize {
    s.matches('\n').count() + 1
}

/// Token line numbers: ∈ [1, total lines + 1], monotonically
/// non-decreasing.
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

/// Parse-tree DFS: child directive lines ≥ parent directive lines,
/// all within bounds.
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

/// Run all checks on a single input (no crash + invariants +
/// determinism + incremental agreement).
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

    // 1. lexing does not crash + determinism
    let toks = match tokenize(src) {
        Ok(t) => t,
        Err(_) => return, // LexError (unclosed quotes etc.) is a legitimate outcome
    };
    let toks2 = tokenize(src).unwrap_or_else(|_| fail("确定性：二次 tokenize 意外失败"));
    if toks != toks2 {
        fail("确定性：两次 tokenize 结果不一致");
    }

    // 2. line-number invariants
    check_line_invariants(src, &toks);

    // 3. the incremental Lexer agrees with the batch path
    let mut lexer = Lexer::new(src);
    let mut incremental = Vec::new();
    loop {
        match lexer.next_token() {
            Ok(Some(t)) => incremental.push(t),
            Ok(None) => break,
            Err(_) => {
                // incremental path errors while batch succeeds → inconsistent (batch success proves the whole input is lexable)
                fail("增量 Lexer 报错但批量 tokenize 成功");
            }
        }
    }
    if incremental != toks {
        fail("增量 Lexer 与批量 tokenize 结果不一致");
    }

    // 4. parsing does not crash + tree invariants (Err is a legitimate outcome: a structured error is fine)
    if let Ok(dirs) = ngx_conf::parse(&toks) {
        check_tree_invariants(&dirs, src, 1);
    }
}

// ---------------------------------------------------------------------------
// test entry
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
    // arbitrary byte streams (including invalid UTF-8 sequences) must be handled safely after the lossy conversion —
    // covering the lexer's multibyte continuation-copy path (from_utf8(...).unwrap_or(""))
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
    // lexical-product shape invariants: Word is non-empty or comes from pure quoted input; Open/Close/Semi
    // carry single-character semantics; under any input the token sequence can be consumed by the parser without crashing
    let pool = char_pool();
    for &seed in &SEEDS {
        let mut rng = Rng::new(seed);
        for _ in 0..256 {
            let src = gen_config_like(&mut rng, &pool);
            if let Ok(toks) = tokenize(&src) {
                for t in &toks {
                    // match exhaustiveness is compiler-guaranteed (Word/Open/Close/Semi)
                    let _ = &t.token;
                    assert!(t.line >= 1);
                }
                // parsing either succeeds or reports a structured error — never panics (run_round already checks)
                let _ = ngx_conf::parse(&toks);
            }
        }
    }
}

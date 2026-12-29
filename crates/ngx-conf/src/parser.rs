//! # Syntax analysis: token stream → directive tree
//!
//! Mirrors nginx `src/core/ngx_conf_file.c` / `ngx_conf_module.c`:
//! nginx validates directives against the `ngx_command_t` registry
//! while parsing; here the parser first produces a generic directive
//! tree ([`Directive`]) and semantic validation/expansion is done by
//! the upper layers (main program, http layer) dispatching on
//! directive names.
//!
//! ```
//! use ngx_conf::{parse, tokenize};
//!
//! let dirs = parse(&tokenize("events { worker_connections 1024; }").unwrap()).unwrap();
//! assert_eq!(dirs[0].name, "events");
//! assert_eq!(dirs[0].block.as_ref().unwrap()[0].args, vec!["1024"]);
//! ```

use crate::lexer::{Spanned, Token};

/// One configuration directive: name + argument list + optional block.
///
/// ```
/// use ngx_conf::{parse, tokenize};
///
/// let dirs = parse(&tokenize("error_log logs/error.log warn;").unwrap()).unwrap();
/// assert_eq!(dirs[0].name, "error_log");
/// assert_eq!(dirs[0].args, vec!["logs/error.log", "warn"]);
/// assert!(dirs[0].block.is_none());
/// assert_eq!(dirs[0].line, 1);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directive {
    /// Directive name (first word).
    pub name: String,
    /// Arguments (words before `;` or `{`).
    pub args: Vec<String>,
    /// Block content (`{ ... }`); `None` when the directive has no block.
    pub block: Option<Vec<Directive>>,
    /// Line number of the directive name (1-based, mirroring nginx
    /// conf_file line tracking).
    pub line: usize,
}

/// Syntax errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// Expected a specific token but found another (nginx conf_file
    /// error style).
    Unexpected {
        expected: &'static str,
        found: String,
        line: usize,
    },
    /// Input ended with the structure unclosed (mirrors "unexpected
    /// end of file" errors).
    Eof { expected: &'static str },
    /// Stray `}`.
    UnexpectedClose { line: usize },
    /// Block nesting too deep. Deviation note: the nginx parser is an
    /// iterative state machine without a depth limit; this recursive
    /// descent implementation must cap depth to survive adversarial
    /// input (stack overflow — see the fuzz tests).
    NestingTooDeep { line: usize },
}

/// Maximum block nesting depth. Each recursion level consumes two
/// stack frames (`parse_directive` + `parse_block`); 512 levels leave
/// ample margin on a 2 MiB test-thread stack and far exceed real
/// nginx configurations (typically < 10 levels).
pub const MAX_NESTING_DEPTH: usize = 512;

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Unexpected {
                expected,
                found,
                line,
            } => {
                write!(f, "line {}: expected {}, found `{}`", line, expected, found)
            }
            ParseError::Eof { expected } => {
                write!(f, "unexpected end of file, expected {}", expected)
            }
            ParseError::UnexpectedClose { line } => {
                write!(f, "line {}: unexpected `}}`", line)
            }
            ParseError::NestingTooDeep { line } => {
                write!(f, "line {}: nesting too deep", line)
            }
        }
    }
}

impl std::error::Error for ParseError {}

fn token_desc(tok: &Token) -> String {
    match tok {
        Token::Word(w) => w.clone(),
        Token::Open => "{".into(),
        Token::Close => "}".into(),
        Token::Semi => ";".into(),
    }
}

/// Parse a token stream into a directive tree.
///
/// ```
/// use ngx_conf::{parse, tokenize, ParseError};
///
/// // Well-formed input
/// let dirs = parse(&tokenize("foo bar;").unwrap()).unwrap();
/// assert_eq!(dirs[0].args, vec!["bar"]);
///
/// // Unclosed block → Eof error
/// assert!(matches!(
///     parse(&tokenize("events {").unwrap()),
///     Err(ParseError::Eof { .. })
/// ));
/// ```
pub fn parse(tokens: &[Spanned]) -> Result<Vec<Directive>, ParseError> {
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
    };
    p.parse_block(true)
}

struct Parser<'a> {
    tokens: &'a [Spanned],
    pos: usize,
    /// Current block nesting depth (stack-overflow guard, see MAX_NESTING_DEPTH)
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Spanned> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<&'a Spanned> {
        let s = self.peek()?;
        self.pos += 1;
        Some(s)
    }

    /// Parse directives until the block ends (`}`) or top-level input ends.
    fn parse_block(&mut self, top: bool) -> Result<Vec<Directive>, ParseError> {
        let mut dirs = Vec::new();
        loop {
            match self.peek() {
                None => {
                    if top {
                        return Ok(dirs);
                    }
                    return Err(ParseError::Eof { expected: "}" });
                }
                Some(s) if s.token == Token::Close => {
                    if top {
                        let line = s.line;
                        return Err(ParseError::UnexpectedClose { line });
                    }
                    self.bump();
                    return Ok(dirs);
                }
                Some(_) => dirs.push(self.parse_directive()?),
            }
        }
    }

    /// Parse a single directive: word(args...) (`;` | `{` block `}`).
    fn parse_directive(&mut self) -> Result<Directive, ParseError> {
        let name = match self.bump() {
            Some(Spanned {
                token: Token::Word(w),
                ..
            }) => w.clone(),
            Some(s) => {
                return Err(ParseError::Unexpected {
                    expected: "directive name",
                    found: token_desc(&s.token),
                    line: s.line,
                })
            }
            None => {
                return Err(ParseError::Eof {
                    expected: "directive name",
                })
            }
        };
        let line = self.tokens[self.pos - 1].line;

        let mut args = Vec::new();
        loop {
            match self.peek() {
                Some(Spanned {
                    token: Token::Word(w),
                    ..
                }) => {
                    args.push(w.clone());
                    self.bump();
                }
                Some(Spanned {
                    token: Token::Semi, ..
                }) => {
                    self.bump();
                    return Ok(Directive {
                        name,
                        args,
                        block: None,
                        line,
                    });
                }
                Some(Spanned {
                    token: Token::Open, ..
                }) => {
                    self.bump();
                    // depth limit: recursive descent prevents stack overflow (nginx uses an iterative state machine without this
                    // limit — deviation recorded in docs, see the MAX_NESTING_DEPTH comment)
                    if self.depth >= MAX_NESTING_DEPTH {
                        return Err(ParseError::NestingTooDeep { line });
                    }
                    self.depth += 1;
                    let block = self.parse_block(false);
                    self.depth -= 1;
                    return Ok(Directive {
                        name,
                        args,
                        block: Some(block?),
                        line,
                    });
                }
                Some(s) => {
                    // `}` is handled by parse_block; meeting one here is an illegal structure
                    let desc = token_desc(&s.token);
                    let ln = s.line;
                    return Err(ParseError::Unexpected {
                        expected: "; or {",
                        found: desc,
                        line: ln,
                    });
                }
                None => {
                    return Err(ParseError::Eof { expected: ";" });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::tokenize;

    fn parse_src(src: &str) -> Result<Vec<Directive>, ParseError> {
        parse(&tokenize(src).unwrap())
    }

    #[test]
    fn flat_directives() {
        let dirs = parse_src("worker_processes auto;\npid logs/nginx.pid;\n").unwrap();
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0].name, "worker_processes");
        assert_eq!(dirs[0].args, vec!["auto"]);
        assert_eq!(dirs[0].block, None);
        assert_eq!(dirs[1].line, 2);
    }

    #[test]
    fn nested_blocks() {
        let dirs = parse_src(
            r#"
            events {
                worker_connections 1024;
            }
            http {
                server {
                    listen 80;
                }
            }
            "#,
        )
        .unwrap();
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0].name, "events");
        assert_eq!(dirs[0].args, Vec::<String>::new(), "块指令可无参数");
        let ev = dirs[0].block.as_ref().unwrap();
        assert_eq!(ev[0].name, "worker_connections");
        assert_eq!(ev[0].args, vec!["1024"]);

        let http = &dirs[1].block.as_ref().unwrap()[0];
        assert_eq!(http.name, "server");
        assert_eq!(http.block.as_ref().unwrap()[0].args, vec!["80"]);
    }

    #[test]
    fn multi_arg_and_quoted() {
        let dirs = parse_src(r#"access_log "logs/a b.log" combined;"#).unwrap();
        assert_eq!(dirs[0].args, vec!["logs/a b.log", "combined"]);
    }

    #[test]
    fn empty_input() {
        assert!(parse_src("").unwrap().is_empty());
        assert!(parse_src("# only comment").unwrap().is_empty());
    }

    #[test]
    fn error_missing_semi() {
        let err = parse_src("foo bar\nbaz").unwrap_err();
        // After "bar" a Word "baz" follows — still a valid argument sequence; the truly missing semicolon only surfaces at EOF
        assert!(matches!(err, ParseError::Eof { expected: ";" }));
    }

    #[test]
    fn error_unclosed_block() {
        let err = parse_src("events {").unwrap_err();
        assert_eq!(err, ParseError::Eof { expected: "}" });
    }

    #[test]
    fn error_unexpected_close() {
        let err = parse_src("}").unwrap_err();
        assert_eq!(err, ParseError::UnexpectedClose { line: 1 });
    }

    #[test]
    fn error_close_in_middle() {
        // an early close inside a block is legal (it ends the outer block);
        // but an extra top-level } is an error — covered above. Here we test block-nesting mismatch:
        let err = parse_src("a { b { c; } } }").unwrap_err();
        assert!(matches!(err, ParseError::UnexpectedClose { .. }));
    }

    #[test]
    fn line_numbers() {
        let dirs = parse_src("a;\n\nb {\nc;\n}\nd;\n").unwrap();
        assert_eq!(dirs[0].line, 1);
        assert_eq!(dirs[1].line, 3);
        assert_eq!(dirs[1].block.as_ref().unwrap()[0].line, 4);
        assert_eq!(dirs[2].line, 6);
    }

    #[test]
    fn nesting_within_limit_ok() {
        // 100 levels of nesting (below MAX_NESTING_DEPTH=512) parses fine
        let depth = 100;
        let mut src = String::new();
        for _ in 0..depth {
            src.push_str("blk {\n");
        }
        src.push_str("inner;");
        for _ in 0..depth {
            src.push_str("}\n");
        }
        let dirs = parse_src(&src).unwrap();
        // walk down the innermost path to verify the structure: dirs[0]=blk1, depth-1 steps to blk100,
        // whose first entry inside the block is inner
        let mut cur = &dirs[0];
        for _ in 0..depth - 1 {
            cur = &cur.block.as_ref().unwrap()[0];
        }
        let inner = &cur.block.as_ref().unwrap()[0];
        assert_eq!(inner.name, "inner");
    }

    #[test]
    fn deep_nesting_rejected_not_crash() {
        // adversarial input: exceeding the depth limit → an error rather than a stack overflow (the risk fuzz uncovered).
        // note the "a{" form (directive name + block start) is needed to reach recursion; a bare "{" sequence
        // reports Unexpected at the first token (directive name expected) — never reaching the deep levels.
        let src = "a{".repeat(MAX_NESTING_DEPTH + 50);
        let err = parse_src(&src).unwrap_err();
        assert!(
            matches!(err, ParseError::NestingTooDeep { .. }),
            "{:?}",
            err
        );
        assert!(err.to_string().contains("nesting too deep"));

        // boundary confirmation: exactly MAX_NESTING_DEPTH levels (correctly closed) parses successfully
        let mut src2 = String::new();
        for _ in 0..MAX_NESTING_DEPTH {
            src2.push_str("a{");
        }
        src2.push_str("x;");
        for _ in 0..MAX_NESTING_DEPTH {
            src2.push('}');
        }
        let dirs2 = parse_src(&src2).unwrap();
        let mut cur = &dirs2[0];
        for _ in 0..MAX_NESTING_DEPTH - 1 {
            cur = &cur.block.as_ref().unwrap()[0];
        }
        assert_eq!(cur.block.as_ref().unwrap()[0].name, "x");
    }

    #[test]
    fn sibling_blocks_do_not_accumulate_depth() {
        // sibling blocks each have depth=1 and must not accumulate into a false positive
        let src = "a { x; }\n".repeat(600);
        let dirs = parse_src(&src).unwrap();
        assert_eq!(dirs.len(), 600);
    }

    #[test]
    fn display_errors() {
        let e = ParseError::Unexpected {
            expected: ";",
            found: "foo".into(),
            line: 3,
        };
        assert_eq!(e.to_string(), "line 3: expected ;, found `foo`");
    }
}

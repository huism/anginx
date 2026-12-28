//! # Configuration file lexer
//!
//! Mirrors nginx `src/core/ngx_conf_file.c`'s `ngx_conf_read_token()`:
//!
//! - separators: whitespace; `#` comments run to end of line
//! - single-character tokens: `{`, `}`, `;`
//! - words: runs of non-special characters; quoted (`'`/`"`) content
//!   is merged into the current word (nginx in-word quote splicing —
//!   `foo"bar baz"` is one word)
//! - quotes carry no escape processing (same as nginx)
//!
//! ```
//! use ngx_conf::tokenize;
//!
//! let tokens = tokenize(r#"worker_processes auto; # comment"#).unwrap();
//! assert_eq!(tokens[0].token.to_string(), "worker_processes");
//! ```

/// A lexical token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A word (unquoted text spliced with quoted content).
    Word(String),
    /// `{`
    Open,
    /// `}`
    Close,
    /// `;`
    Semi,
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Token::Word(w) => f.write_str(w),
            Token::Open => f.write_str("{"),
            Token::Close => f.write_str("}"),
            Token::Semi => f.write_str(";"),
        }
    }
}

/// A token with its line number (mirrors nginx conf_file line
/// tracking, used for error localization).
///
/// ```
/// use ngx_conf::{tokenize, Token};
///
/// let tokens = tokenize("foo\nbar").unwrap();
/// assert_eq!(tokens[1].line, 2);
/// assert_eq!(tokens[1].token, Token::Word("bar".into()));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spanned {
    /// The token itself.
    pub token: Token,
    /// 1-based line number.
    pub line: usize,
}

/// Lexical errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexError {
    /// Unclosed quote (mirrors nginx "unexpected end of file in
    /// quoted string").
    UnexpectedEndInQuote { line: usize },
}

impl std::fmt::Display for LexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LexError::UnexpectedEndInQuote { line } => {
                write!(f, "line {}: unexpected end of file in quoted string", line)
            }
        }
    }
}

impl std::error::Error for LexError {}

/// Incremental lexer over a configuration source.
pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> Lexer<'a> {
    /// Create a lexer over `src`.
    ///
    /// ```
    /// use ngx_conf::{Lexer, Token};
    ///
    /// let mut lx = Lexer::new("foo;");
    /// assert_eq!(lx.next_token().unwrap().unwrap().token, Token::Word("foo".into()));
    /// assert_eq!(lx.next_token().unwrap().unwrap().token, Token::Semi);
    /// assert!(lx.next_token().unwrap().is_none());
    /// ```
    pub fn new(src: &'a str) -> Lexer<'a> {
        Lexer {
            src: src.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
        }
        Some(b)
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(b) if b.is_ascii_whitespace() => {
                    self.bump();
                }
                Some(b'#') => {
                    // 注释至行尾（对照 ngx_conf_read_token 的 '#' 分支）
                    while let Some(c) = self.peek() {
                        if c == b'\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                _ => break,
            }
        }
    }

    /// Read the next token; `None` means end of input.
    pub fn next_token(&mut self) -> Result<Option<Spanned>, LexError> {
        self.skip_whitespace_and_comments();
        let Some(b) = self.peek() else {
            return Ok(None);
        };
        let line = self.line;

        let token = match b {
            b'{' => {
                self.bump();
                Token::Open
            }
            b'}' => {
                self.bump();
                Token::Close
            }
            b';' => {
                self.bump();
                Token::Semi
            }
            _ => self.read_word()?,
        };
        Ok(Some(Spanned { token, line }))
    }
}

impl<'a> Lexer<'a> {
    /// Read one word: a run of non-special characters with quoted
    /// segments merged in (mirrors ngx_conf_read_token's behaviour of
    /// joining quoted and unquoted parts into a single token).
    fn read_word(&mut self) -> Result<Token, LexError> {
        let mut out = String::new();
        let mut quoted = false; // 当前是否处于引号内
        let mut got_any = false;

        loop {
            let Some(b) = self.peek() else {
                if quoted {
                    return Err(LexError::UnexpectedEndInQuote { line: self.line });
                }
                break;
            };

            if quoted {
                // 引号内：任意字符（含空白/特殊字符）直到闭合引号
                if b == b'\'' || b == b'"' {
                    self.bump();
                    quoted = false;
                } else {
                    // 按 UTF-8 边界复制多字节字符
                    let start = self.pos;
                    self.bump();
                    while let Some(c) = self.peek() {
                        if c >= 0x80 {
                            self.bump();
                        } else {
                            break;
                        }
                    }
                    out.push_str(std::str::from_utf8(&self.src[start..self.pos]).unwrap_or(""));
                }
                got_any = true;
                continue;
            }

            match b {
                b'\'' | b'"' => {
                    self.bump();
                    quoted = true;
                    got_any = true;
                }
                c if c.is_ascii_whitespace()
                    || c == b'{'
                    || c == b'}'
                    || c == b';'
                    || c == b'#' =>
                {
                    break;
                }
                _ => {
                    // 普通字符（含多字节 UTF-8）：首字节 + 后续续字节（>= 0x80）
                    let start = self.pos;
                    self.bump();
                    while self.peek().is_some_and(|c| c >= 0x80) {
                        self.bump();
                    }
                    out.push_str(std::str::from_utf8(&self.src[start..self.pos]).unwrap_or(""));
                    got_any = true;
                }
            }
        }

        if !got_any {
            // 不应发生（调用方已排除特殊字符）；防御性返回空词
            return Ok(Token::Word(String::new()));
        }
        Ok(Token::Word(out))
    }
}

/// Convenience: collect all tokens at once.
///
/// ```
/// use ngx_conf::{tokenize, Token};
///
/// let tokens = tokenize("server { listen 80; }").unwrap();
/// assert_eq!(tokens.len(), 6); // server { listen 80 ; }
/// assert_eq!(tokens[1].token, Token::Open);
/// ```
pub fn tokenize(src: &str) -> Result<Vec<Spanned>, LexError> {
    let mut lexer = Lexer::new(src);
    let mut out = Vec::new();
    while let Some(tok) = lexer.next_token()? {
        out.push(tok);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_directive() {
        let toks = tokenize("worker_processes  auto;").unwrap();
        assert_eq!(
            toks,
            vec![
                Spanned {
                    token: Token::Word("worker_processes".into()),
                    line: 1
                },
                Spanned {
                    token: Token::Word("auto".into()),
                    line: 1
                },
                Spanned {
                    token: Token::Semi,
                    line: 1
                },
            ]
        );
    }

    #[test]
    fn braces_and_blocks() {
        // events { worker_connections 1024; } → 6 个 token
        let toks = tokenize("events { worker_connections 1024; }").unwrap();
        assert_eq!(toks[0].token, Token::Word("events".into()));
        assert_eq!(toks[1].token, Token::Open);
        assert_eq!(toks.len(), 6);
        assert_eq!(toks[5].token, Token::Close);
    }

    #[test]
    fn comments() {
        let toks = tokenize("# leading comment\npid logs/nginx.pid;  # trailing\n").unwrap();
        assert_eq!(toks.len(), 3);
        assert_eq!(toks[0].line, 2, "注释后行号应递增");
        assert_eq!(toks[0].token, Token::Word("pid".into()));
    }

    #[test]
    fn quoted_words() {
        // 引号内空白保留（对照 nginx 词内引号）
        let toks = tokenize(r#"error_log "logs/error with space.log";"#).unwrap();
        assert_eq!(
            toks[1].token,
            Token::Word("logs/error with space.log".into())
        );
    }

    #[test]
    fn mixed_quoted_unquoted() {
        // listen "8080" # comment → [listen, 8080]，# 后内容被注释
        let toks = tokenize(r#"listen "8080" # comment"#).unwrap();
        assert_eq!(toks.len(), 2);
        assert_eq!(toks[0].token, Token::Word("listen".into()));
        assert_eq!(toks[1].token, Token::Word("8080".into()));
    }

    #[test]
    fn word_internal_quotes() {
        // set $x foo"bar baz"; → set / $x / "foobar baz" / ;（nginx 词内引号语义）
        let toks = tokenize(r#"set $x foo"bar baz";"#).unwrap();
        assert_eq!(toks[0].token, Token::Word("set".into()));
        assert_eq!(toks[1].token, Token::Word("$x".into()));
        assert_eq!(toks[2].token, Token::Word("foobar baz".into()));
        assert_eq!(toks[3].token, Token::Semi);
    }

    #[test]
    fn unterminated_quote() {
        let err = tokenize("foo \"bar").unwrap_err();
        assert_eq!(err, LexError::UnexpectedEndInQuote { line: 1 });
    }

    #[test]
    fn multiline_line_tracking() {
        let toks = tokenize("a;\nb b;\n{ c }").unwrap();
        assert_eq!(toks[0].line, 1);
        assert_eq!(toks[3].line, 2);
        assert_eq!(toks[5].token, Token::Open);
        assert_eq!(toks[5].line, 3);
    }

    #[test]
    fn empty_and_whitespace_only() {
        assert!(tokenize("").unwrap().is_empty());
        assert!(tokenize("  \n\t # x \n").unwrap().is_empty());
    }

    #[test]
    fn utf8_word() {
        let toks = tokenize("路径 /中文/值;").unwrap();
        assert_eq!(toks[0].token, Token::Word("路径".into()));
        assert_eq!(toks[1].token, Token::Word("/中文/值".into()));
    }
}

//! # Configuration file lexer
//!
//! Mirrors nginx `src/core/ngx_conf_file.c`'s `ngx_conf_read_token()`:
//!
//! - separators: whitespace; `#` comments run to end of line
//!   (a `#` inside a word is an ordinary character, as in nginx)
//! - single-character tokens: `{`, `}`, `;`
//! - words opening with `'` or `"` enter quote mode of that type: the
//!   opening and closing quote characters are excluded from the word,
//!   whitespace and special characters inside are literal, and a
//!   quote of the *other* type is ordinary content (so
//!   `'$x "$y" z'` yields one word `$x "$y" z`)
//! - quotes inside an unquoted word are ordinary characters; the word
//!   ends at whitespace, `;` or `{` (`}` is literal mid-word)
//! - a `{` directly after `$` is literal content (the `${name}` form);
//!   a closing quote must be followed by whitespace, `;` or `{`
//!   (the `need_space` rule)
//! - backslash escapes: `\"`, `\'`, `\\` decode to the character;
//!   `\t`, `\r`, `\n` decode to the control character; any other
//!   escape keeps the backslash verbatim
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
    /// A word: an unquoted run, or the content between a matched
    /// opening/closing quote pair (quote characters excluded).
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
    /// Character other than whitespace, `;` or `{` directly after a
    /// closing quote (mirrors the nginx `need_space` check:
    /// "unexpected \"%c\"").
    UnexpectedAfterQuote { ch: char, line: usize },
}

impl std::fmt::Display for LexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LexError::UnexpectedEndInQuote { line } => {
                write!(f, "line {}: unexpected end of file in quoted string", line)
            }
            LexError::UnexpectedAfterQuote { ch, line } => {
                write!(
                    f,
                    "line {}: unexpected \"{}\" (after quoted word)",
                    line, ch
                )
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
    // 复制一个字符（含多字节 UTF-8 续字节）到输出。
    fn push_char(&mut self, out: &mut String) {
        let start = self.pos;
        self.bump();
        while self.peek().is_some_and(|c| c >= 0x80) {
            self.bump();
        }
        out.push_str(std::str::from_utf8(&self.src[start..self.pos]).unwrap_or(""));
    }

    // Read one word（对照 ngx_conf_read_token 的词状态机）：
    //
    // - 词首引号（`'`/`"`）进入对应类型的引号模式：开/闭引号字符
    //   不入词；异型引号是词内普通字符（对照 s_quoted/d_quoted
    //   分态——log_format 的 `"$request"` 字面引号由此保留）
    // - 无引号词：引号为普通字符；词终于空白/`;`/`{`（`}` 词内
    //   字面、`#` 词内字面——对照 else 分支仅列空白/`;`/`{`）
    // - `$` 后紧跟 `{` 为字面字符（`${name}` 形态——对照
    //   variable 标志分支）
    // - `\` 转义：下一字符跳过一切特殊处理；`\"`/`\'`/`\\` 解码为
    //   字符本身，`\t`/`\r`/`\n` 解码为控制符，其余转义保留
    //   反斜杠原样（对照拷贝循环的 switch 落穿）
    // - 闭引号后须为空白/`;`/`{`（对照 need_space 检查）
    fn read_word(&mut self) -> Result<Token, LexError> {
        let mut out = String::new();
        let mut quote: Option<u8> = None; // 当前引号类型
        let mut escaped = false; // 上一字符为 `\`（对照 quoted 标志）
        let mut variable = false; // 上一字符为 `$`（对照 variable 标志）

        // 词首引号探测（对照 last_space 分支的 '"/' case——start++ 跳过开引号）
        if matches!(self.peek(), Some(b'\'' | b'"')) {
            let q = self.bump().unwrap_or(b'"');
            quote = Some(q);
        }

        loop {
            let Some(b) = self.peek() else {
                if quote.is_some() {
                    return Err(LexError::UnexpectedEndInQuote { line: self.line });
                }
                break;
            };

            // 转义后的字符：跳过一切特殊处理直接入词（对照 quoted 标志 continue）
            if escaped {
                escaped = false;
                self.push_char(&mut out);
                variable = false;
                continue;
            }

            if b == b'\\' {
                self.bump();
                // 已知转义就地解码；未知转义保留反斜杠、下一字符按字面
                // 处理（对照拷贝循环 switch：\" \' \\ 去反斜杠，
                // \t \r \n 控制符，其余落穿原样拷贝）
                match self.peek() {
                    Some(nb @ (b't' | b'r' | b'n' | b'"' | b'\'' | b'\\')) => {
                        self.bump();
                        match nb {
                            b't' => out.push('\t'),
                            b'r' => out.push('\r'),
                            b'n' => out.push('\n'),
                            c => out.push(c as char),
                        }
                    }
                    None => out.push('\\'),
                    Some(_) => {
                        out.push('\\');
                        escaped = true;
                    }
                }
                variable = false;
                continue;
            }

            if let Some(q) = quote {
                if b == q {
                    self.bump();
                    // need_space：闭引号后仅允许空白/`;`/`{`/EOF
                    // （对照 need_space 分支——其余字符 EMERG）
                    match self.peek() {
                        None => {}
                        Some(c) if c.is_ascii_whitespace() || c == b';' || c == b'{' => {}
                        Some(c) => {
                            return Err(LexError::UnexpectedAfterQuote {
                                ch: c as char,
                                line: self.line,
                            });
                        }
                    }
                    break;
                }
                self.push_char(&mut out); // 引号内：异型引号/空白/特殊字符一律字面
                variable = false;
                continue;
            }

            // 无引号词内
            if b == b'$' {
                variable = true;
                self.push_char(&mut out);
                continue;
            }
            if b == b'{' && variable {
                // `${name}` 形态：`$` 后的 `{` 是字面字符（对照 continue 分支）
                variable = false;
                self.push_char(&mut out);
                continue;
            }
            variable = false;
            match b {
                c if c.is_ascii_whitespace() || c == b';' || c == b'{' => break,
                _ => self.push_char(&mut out),
            }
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
        // 引号内空白保留（对照 ngx_conf_read_token 引号模式）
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
    fn word_internal_quotes_literal() {
        // set $x foo"bar baz"; → set / $x / foo"bar / baz" / ;
        // （对照 nginx：词内引号为普通字符，空白照常分词——else 分支
        // 无引号模式时 `"` 不参与任何状态）
        let toks = tokenize(r#"set $x foo"bar baz";"#).unwrap();
        assert_eq!(toks[0].token, Token::Word("set".into()));
        assert_eq!(toks[1].token, Token::Word("$x".into()));
        assert_eq!(toks[2].token, Token::Word("foo\"bar".into()));
        assert_eq!(toks[3].token, Token::Word("baz\"".into()));
        assert_eq!(toks[4].token, Token::Semi);
    }

    #[test]
    fn typed_quote_states() {
        // 对照 s_quoted/d_quoted 分态：单引号词内的双引号是字面字符
        // （log_format '$x "$y" z' → 一词 $x "$y" z）；反之亦然
        let toks = tokenize(r#"log_format demo '$remote "$request" $status';"#).unwrap();
        assert_eq!(
            toks[2].token,
            Token::Word(r#"$remote "$request" $status"#.into())
        );
        let toks2 = tokenize(r#"foo "it's here";"#).unwrap();
        assert_eq!(toks2[1].token, Token::Word("it's here".into()));
    }

    #[test]
    fn empty_quoted_word() {
        // "" → 空词（对照 nginx 引号对可为空）
        let toks = tokenize(r#"foo "";"#).unwrap();
        assert_eq!(toks[1].token, Token::Word(String::new()));
    }

    #[test]
    fn escapes_decode() {
        // \" \' \\ → 字符本身；\t \r \n → 控制符；其余转义保留反斜杠
        let toks = tokenize(r#"foo "a\"b" 'c\\d' "e\Lf";"#).unwrap();
        assert_eq!(toks[1].token, Token::Word("a\"b".into()));
        assert_eq!(toks[2].token, Token::Word("c\\d".into()));
        assert_eq!(toks[3].token, Token::Word("e\\Lf".into()));
        // 转义后的字符跳过分词：引号内 \ 后随闭合引号不成对
        let toks2 = tokenize(r#"foo "a\"b c";"#).unwrap();
        assert_eq!(toks2[1].token, Token::Word("a\"b c".into()));
    }

    #[test]
    fn dollar_brace_literal() {
        // ${name} 形态：$ 后的 { 为字面字符（对照 variable 标志）
        let toks = tokenize("log_format x a${uri}b;").unwrap();
        assert_eq!(toks[2].token, Token::Word("a${uri}b".into()));
    }

    #[test]
    fn hash_inside_word_literal() {
        // 词内 # 为普通字符（对照：'#' case 仅在 last_space 分支）
        let toks = tokenize("root /path#dir;").unwrap();
        assert_eq!(toks[1].token, Token::Word("/path#dir".into()));
    }

    #[test]
    fn need_space_after_quote() {
        // 闭引号后非空白/;/ { → 错误（对照 need_space 分支 EMERG）
        let err = tokenize(r#"foo "bar"baz;"#).unwrap_err();
        assert_eq!(err, LexError::UnexpectedAfterQuote { ch: 'b', line: 1 });
        // 闭引号后 #（无空白间隔）同样报错；有空白间隔则正常注释
        tokenize(r##"foo "bar"#c"##).unwrap_err();
        let toks = tokenize(r##"foo "bar" # ok"##).unwrap();
        assert_eq!(toks.len(), 2); // foo / bar（# 后注释不产生 token）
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

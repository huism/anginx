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
                    // comment runs to end of line (cf. the '#' branch of ngx_conf_read_token)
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
    // Copy one character (including multibyte UTF-8 continuation bytes) to the output.
    fn push_char(&mut self, out: &mut String) {
        let start = self.pos;
        self.bump();
        while self.peek().is_some_and(|c| c >= 0x80) {
            self.bump();
        }
        out.push_str(std::str::from_utf8(&self.src[start..self.pos]).unwrap_or(""));
    }

    // Read one word (mirrors the ngx_conf_read_token word state machine):
    //
    // - a word-opening quote ('`/`"`) enters quote mode of that type: the opening and closing
    //   quote characters are excluded from the word; a quote of the other type is an ordinary
    //   in-word character (cf. the s_quoted/d_quoted split state — this is how log_format's
    //   literal "$request" quotes survive)
    // - unquoted word: quotes are ordinary characters; the word ends at whitespace/`;`/`{` —
    //   `}` and `#` are literal mid-word (cf. the else branch listing only whitespace/`;`/`{`)
    // - a `{` directly after `$` is literal (the `${name}` form — cf. the variable-flag branch)
    // - backslash escape: the next character skips all special handling; `\"`/`\'`/`\\` decode
    //   to the character itself, `\t`/`\r`/`\n` decode to control characters, other escapes
    //   keep the backslash verbatim (cf. the copy-loop switch fall-through)
    // - after a closing quote: whitespace/`;`/`{` required (cf. the need_space check)
    fn read_word(&mut self) -> Result<Token, LexError> {
        let mut out = String::new();
        let mut quote: Option<u8> = None; // current quote type
        let mut escaped = false; // previous character was `\` (cf. the quoted flag)
        let mut variable = false; // previous character was `$` (cf. the variable flag)

        // word-opening quote detection (cf. the '"/\' cases in the last_space branch — start++ skips the opening quote)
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

            // character after an escape: skip all special handling and join the word (cf. the quoted-flag continue)
            if escaped {
                escaped = false;
                self.push_char(&mut out);
                variable = false;
                continue;
            }

            if b == b'\\' {
                self.bump();
                // known escapes decode in place; unknown escapes keep the backslash and treat the next
                // character literally (cf. the copy-loop switch: \" \' \\ strip the backslash,
                // \t \r \n control chars, the rest fall through and copy verbatim)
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
                    // need_space: after a closing quote only whitespace/`;`/`{`/EOF are allowed
                    // (cf. the need_space branch — other characters EMERG)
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
                self.push_char(&mut out); // inside quotes: other-type quotes/whitespace/special characters are all literal
                variable = false;
                continue;
            }

            // inside an unquoted word
            if b == b'$' {
                variable = true;
                self.push_char(&mut out);
                continue;
            }
            if b == b'{' && variable {
                // the `${name}` form: a `{` after `$` is a literal character (cf. the continue branch)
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
        // events { worker_connections 1024; } → 6 tokens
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
        // whitespace inside quotes is kept (cf. the ngx_conf_read_token quote mode)
        let toks = tokenize(r#"error_log "logs/error with space.log";"#).unwrap();
        assert_eq!(
            toks[1].token,
            Token::Word("logs/error with space.log".into())
        );
    }

    #[test]
    fn mixed_quoted_unquoted() {
        // listen "8080" # comment → [listen, 8080]; content after # is commented out
        let toks = tokenize(r#"listen "8080" # comment"#).unwrap();
        assert_eq!(toks.len(), 2);
        assert_eq!(toks[0].token, Token::Word("listen".into()));
        assert_eq!(toks[1].token, Token::Word("8080".into()));
    }

    #[test]
    fn word_internal_quotes_literal() {
        // set $x foo"bar baz"; → set / $x / foo"bar / baz" / ;
        // (cf. nginx: in-word quotes are ordinary characters and whitespace still splits words —
        // with no quote mode active a `"` takes part in no state)
        let toks = tokenize(r#"set $x foo"bar baz";"#).unwrap();
        assert_eq!(toks[0].token, Token::Word("set".into()));
        assert_eq!(toks[1].token, Token::Word("$x".into()));
        assert_eq!(toks[2].token, Token::Word("foo\"bar".into()));
        assert_eq!(toks[3].token, Token::Word("baz\"".into()));
        assert_eq!(toks[4].token, Token::Semi);
    }

    #[test]
    fn typed_quote_states() {
        // cf. the s_quoted/d_quoted split state: double quotes inside a single-quoted word
        // are literal (log_format '$x "$y" z' → one word $x "$y" z); and vice versa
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
        // "" → empty word (cf. nginx: a quote pair may be empty)
        let toks = tokenize(r#"foo "";"#).unwrap();
        assert_eq!(toks[1].token, Token::Word(String::new()));
    }

    #[test]
    fn escapes_decode() {
        // \" \' \\ → the character itself; \t \r \n → control chars; other escapes keep the backslash
        let toks = tokenize(r#"foo "a\"b" 'c\\d' "e\Lf";"#).unwrap();
        assert_eq!(toks[1].token, Token::Word("a\"b".into()));
        assert_eq!(toks[2].token, Token::Word("c\\d".into()));
        assert_eq!(toks[3].token, Token::Word("e\\Lf".into()));
        // the escaped character skips word splitting: inside quotes a \ before the closing quote keeps them unpaired
        let toks2 = tokenize(r#"foo "a\"b c";"#).unwrap();
        assert_eq!(toks2[1].token, Token::Word("a\"b c".into()));
    }

    #[test]
    fn dollar_brace_literal() {
        // the ${name} form: a { after $ is a literal character (cf. the variable flag)
        let toks = tokenize("log_format x a${uri}b;").unwrap();
        assert_eq!(toks[2].token, Token::Word("a${uri}b".into()));
    }

    #[test]
    fn hash_inside_word_literal() {
        // a # inside a word is an ordinary character (cf.: the '#' case exists only in the last_space branch)
        let toks = tokenize("root /path#dir;").unwrap();
        assert_eq!(toks[1].token, Token::Word("/path#dir".into()));
    }

    #[test]
    fn need_space_after_quote() {
        // after a closing quote: non-whitespace/;/ { → error (cf. the need_space branch EMERG)
        let err = tokenize(r#"foo "bar"baz;"#).unwrap_err();
        assert_eq!(err, LexError::UnexpectedAfterQuote { ch: 'b', line: 1 });
        // a # right after the closing quote (no whitespace gap) also errors; with a gap it is a normal comment
        tokenize(r##"foo "bar"#c"##).unwrap_err();
        let toks = tokenize(r##"foo "bar" # ok"##).unwrap();
        assert_eq!(toks.len(), 2); // foo / bar (the # comment produces no token)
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

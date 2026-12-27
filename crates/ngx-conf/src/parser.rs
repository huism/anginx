//! 语法分析：token 流 → 指令树。
//!
//! 对照 nginx `src/core/ngx_conf_file.c` / `ngx_conf_module.c`：
//! nginx 用 `ngx_command_t` 注册表在解析时同步校验指令；
//! 本项目 M1 先产出通用指令树（Directive），语义校验/展开由上层
//! （主程序、http 层）按指令名分派，后续里程碑再引入注册表模式。

use crate::lexer::{Spanned, Token};

/// 一条配置指令：名字 + 参数列表 + 可选块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directive {
    /// 指令名（第一个词）。
    pub name: String,
    /// 参数（`;` 或 `{` 之前的词）。
    pub args: Vec<String>,
    /// 块内容（`{ ... }`），无块为 None。
    pub block: Option<Vec<Directive>>,
    /// 指令名所在行号（1-based，对照 nginx conf_file 行跟踪）。
    pub line: usize,
}

/// 语法错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// 期望某 token 但遇到别的（对照 nginx conf_file 的报错风格）。
    Unexpected {
        expected: &'static str,
        found: String,
        line: usize,
    },
    /// 输入结束但结构未闭合（对照 "unexpected end of file" 类报错）。
    Eof { expected: &'static str },
    /// 多余的 `}`。
    UnexpectedClose { line: usize },
}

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

/// 解析 token 流为指令树。
pub fn parse(tokens: &[Spanned]) -> Result<Vec<Directive>, ParseError> {
    let mut p = Parser { tokens, pos: 0 };
    p.parse_block(true)
}

struct Parser<'a> {
    tokens: &'a [Spanned],
    pos: usize,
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

    /// 解析指令序列直到块结束（`}`）或顶层输入结束。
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

    /// 解析单条指令：word(args...) (`;` | `{` block `}`)。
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
                    let block = self.parse_block(false)?;
                    return Ok(Directive {
                        name,
                        args,
                        block: Some(block),
                        line,
                    });
                }
                Some(s) => {
                    // `}` 由 parse_block 处理；此处遇到属于非法结构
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
        // "bar" 后遇到 Word "baz"——仍属合法参数序列；真正缺分号在 EOF 暴露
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
        // 块内提前闭合是合法的（属于外层块的结束）；
        // 但顶层多余 } 报错——上面已覆盖。此处测块嵌套错配：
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
    fn display_errors() {
        let e = ParseError::Unexpected {
            expected: ";",
            found: "foo".into(),
            line: 3,
        };
        assert_eq!(e.to_string(), "line 3: expected ;, found `foo`");
    }
}

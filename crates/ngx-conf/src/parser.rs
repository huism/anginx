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
    /// 块嵌套过深（对照偏差：nginx 解析器为迭代状态机无栈深限制；
    /// 本实现为递归下降，须限制深度防止对抗性输入栈溢出——见 fuzz 测试）。
    NestingTooDeep { line: usize },
}

/// 最大块嵌套深度。递归下降每层消耗 parse_directive + parse_block
/// 两个栈帧；512 层在 2MiB 测试线程栈下安全余量充足，且远超
/// 现实 nginx 配置嵌套（通常 < 10 层）。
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

/// 解析 token 流为指令树。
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
    /// 当前块嵌套深度（防栈溢出，见 MAX_NESTING_DEPTH）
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
                    // 深度限制：递归下降防栈溢出（nginx 为迭代状态机无此
                    // 限制——偏差记录于 docs，见 MAX_NESTING_DEPTH 注释）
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
    fn nesting_within_limit_ok() {
        // 100 层嵌套（低于 MAX_NESTING_DEPTH=512）正常解析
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
        // 沿最内层走到底验证结构：dirs[0]=blk1，走 depth-1 步到 blk100，
        // 其块内首条即 inner
        let mut cur = &dirs[0];
        for _ in 0..depth - 1 {
            cur = &cur.block.as_ref().unwrap()[0];
        }
        let inner = &cur.block.as_ref().unwrap()[0];
        assert_eq!(inner.name, "inner");
    }

    #[test]
    fn deep_nesting_rejected_not_crash() {
        // 对抗性输入：超过深度限制 → 报错而非栈溢出（fuzz 发现的风险点）。
        // 注意须用 "a{" 形态（指令名 + 块开始）才能进入递归；裸 "{" 序列
        // 在首 token 即报 Unexpected（directive name 期望），到不了深处。
        let src = "a{".repeat(MAX_NESTING_DEPTH + 50);
        let err = parse_src(&src).unwrap_err();
        assert!(
            matches!(err, ParseError::NestingTooDeep { .. }),
            "{:?}",
            err
        );
        assert!(err.to_string().contains("nesting too deep"));

        // 边界确认：恰好 MAX_NESTING_DEPTH 层（正确闭合）解析成功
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
        // 兄弟块各自 depth=1，不应累积触发误报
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

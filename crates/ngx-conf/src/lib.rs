//! ngx-conf：配置解析层。
//!
//! 对照 nginx `src/core/ngx_conf_file.c`、`ngx_conf_module.c`：
//! - [`lexer`]：词法分析（`ngx_conf_read_token` 语义：token、注释、引号）
//! - [`parser`]：语法结构（指令 + 参数 + 块 → Directive 树）
//! - 指令注册表/语义校验：后续里程碑引入（对照 `ngx_command_t`）
//! - `include` / 环境变量展开（`$VAR`）→ 按需实现

pub mod lexer;
pub mod parser;

pub use lexer::{tokenize, LexError, Lexer, Spanned, Token};
pub use parser::{parse, Directive, ParseError, MAX_NESTING_DEPTH};

#[cfg(test)]
mod tests {
    use super::*;

    /// 端到端：解析一份模拟 nginx.conf 的配置。
    #[test]
    fn parse_typical_nginx_conf() {
        let src = r#"
            # 顶层
            worker_processes  auto;
            error_log  logs/error.log  warn;

            events {
                worker_connections  1024;
            }

            http {
                include  mime.types;
                default_type  application/octet-stream;
                sendfile      on;
                keepalive_timeout  65;

                server {
                    listen       8080;
                    server_name  localhost;

                    location / {
                        root   html;
                        index  index.html;
                    }
                }
            }
        "#;
        let dirs = parse(&tokenize(src).unwrap()).unwrap();

        assert_eq!(dirs.len(), 4);
        assert_eq!(dirs[0].name, "worker_processes");
        assert_eq!(dirs[0].args, vec!["auto"]);
        assert_eq!(dirs[1].name, "error_log");
        assert_eq!(dirs[1].args, vec!["logs/error.log", "warn"]);

        let events = &dirs[2];
        assert_eq!(events.name, "events");
        assert_eq!(events.block.as_ref().unwrap()[0].args, vec!["1024"]);

        let http = &dirs[3];
        assert_eq!(http.name, "http");
        // http 块内：include(0) default_type(1) sendfile(2) keepalive_timeout(3) server(4)
        let server = &http.block.as_ref().unwrap()[4];
        assert_eq!(server.name, "server");
        let location = &server.block.as_ref().unwrap()[2];
        assert_eq!(location.name, "location");
        assert_eq!(location.args, vec!["/"]);
        assert_eq!(location.block.as_ref().unwrap()[0].args, vec!["html"]);
    }
}

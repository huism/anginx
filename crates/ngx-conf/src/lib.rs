//! # ngx-conf — configuration parsing layer
//!
//! Mirrors nginx `src/core/ngx_conf_file.c` / `ngx_conf_module.c`:
//!
//! - [`lexer`] — tokenization (`ngx_conf_read_token` semantics:
//!   tokens, comments, in-word quotes)
//! - [`parser`] — syntax structure (directive + args + block →
//!   [`Directive`] tree)
//! - Directive registry / semantic validation lives in the upper
//!   layers (contrast: nginx's `ngx_command_t`)
//!
//! ## Quick start
//!
//! ```
//! use ngx_conf::{parse, tokenize};
//!
//! let src = "worker_processes auto;\nevents { worker_connections 1024; }";
//! let dirs = parse(&tokenize(src).unwrap()).unwrap();
//!
//! assert_eq!(dirs[0].name, "worker_processes");
//! assert_eq!(dirs[0].args, vec!["auto"]);
//! assert_eq!(dirs[1].name, "events");
//! assert_eq!(dirs[1].block.as_ref().unwrap()[0].args, vec!["1024"]);
//! ```
//!
//! `include` / environment-variable expansion (`$VAR`) are not part
//! of this crate (implemented on demand by upper layers).

pub mod lexer;
pub mod parser;

pub use lexer::{tokenize, LexError, Lexer, Spanned, Token};
pub use parser::{parse, Directive, ParseError, MAX_NESTING_DEPTH};

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end: parse a simulated nginx.conf configuration.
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
        // inside the http block: include(0) default_type(1) sendfile(2) keepalive_timeout(3) server(4)
        let server = &http.block.as_ref().unwrap()[4];
        assert_eq!(server.name, "server");
        let location = &server.block.as_ref().unwrap()[2];
        assert_eq!(location.name, "location");
        assert_eq!(location.args, vec!["/"]);
        assert_eq!(location.block.as_ref().unwrap()[0].args, vec!["html"]);
    }
}

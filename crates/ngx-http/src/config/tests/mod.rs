//! Config tests: the shared harness (directive builders and the
//! parse helper) plus the per-domain test modules.

use super::*;
use ngx_conf::{parse, tokenize, Directive};
use std::path::{Path, PathBuf};

fn dirs(src: &str) -> Vec<Directive> {
    parse(&tokenize(src).unwrap()).unwrap()
}

fn http_block(src: &str) -> Vec<Directive> {
    // src is content **inside** the http block
    dirs(src)
}

/// Directive constructor for parse-function unit tests.
fn dir(name: &str, args: &[&str]) -> Directive {
    Directive {
        name: name.to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        block: None,
        line: 1,
    }
}

mod fastcgi;
mod http;
mod parse;
mod server;
mod upstream;

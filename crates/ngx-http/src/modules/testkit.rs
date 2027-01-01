//! Shared test harness for the built-in modules: request /
//! config / server builders and the response-header reader
//! used by the per-module unit tests.

use crate::config::HttpConfig;
use crate::config::ServerConfig;
use crate::parse::Method;
use crate::parse::{HttpVersion, ParsedHeader, ParsedRequest, RequestLine, UriFlags};
use std::net::SocketAddr;
use std::path::PathBuf;

pub fn req(
    method: Method,
    version: HttpVersion,
    uri: &str,
    headers: &[(&str, &[u8])],
) -> ParsedRequest {
    ParsedRequest {
        line: RequestLine {
            method,
            uri: uri.as_bytes().to_vec(),
            args: None,
            version,
            uri_flags: UriFlags::default(),
        },
        headers: headers
            .iter()
            .map(|(n, v)| ParsedHeader {
                name: n.as_bytes().to_vec(),
                value: v.to_vec(),
                invalid: false,
            })
            .collect(),
    }
}

pub fn base_http() -> HttpConfig {
    HttpConfig {
        sub_filter: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        if_modified_since: Default::default(),
        servers: vec![],
        access_log: None,
        log_formats: Vec::new(),
        error_pages: vec![],
        client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
        gzip: crate::gzip::GzipConfig::default(),
        upstreams: vec![],
        module_kv: Vec::new(),
        keepalive_timeout: None,
        client_header_timeout: None,
        resolver: None,
        resolver_timeout: None,
        max_ranges: crate::config::DEFAULT_MAX_RANGES,
        next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
        next_upstream_tries: 0,
        next_upstream_timeout: std::time::Duration::ZERO,
    }
}

/// Header lookup (HttpResponse has no header() convenience method — local test-side implementation)
pub fn hdr<'a>(resp: &'a crate::response::HttpResponse, name: &str) -> Option<&'a str> {
    resp.headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub fn base_server() -> ServerConfig {
    ServerConfig {
        sub_filter: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        if_modified_since: None,
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        fastcgi: Default::default(),
        server_name: vec![],
        default_server: false,
        root: PathBuf::from("html"),
        index: vec!["index.html".into()],
        locations: vec![],
        etag: false,
        autoindex: false,
        error_pages: None,
        client_max_body_size: None,
        gzip: Default::default(),
        proxy_pass: None,
        proxy_timeout: Default::default(),
        ssl: false,
        reuseport: false,
        ssl_certificate: None,
        ssl_certificate_key: None,
        keepalive_timeout: None,
        client_header_timeout: None,
        resolver: None,
        resolver_timeout: None,
        max_ranges: None,
        next_upstream: None,
        next_upstream_tries: None,
        next_upstream_timeout: None,
    }
}

pub fn loc_base() -> crate::config::LocationConfig {
    crate::config::LocationConfig {
        kind: crate::config::LocationKind::Prefix,
        fastcgi: Default::default(),
        sendfile: None,
        proxy_intercept_errors: None,
        prefix: "/".into(),
        regex: None,
        if_modified_since: None,
        root: None,
        index: None,
        etag: None,
        autoindex: None,
        error_pages: None,
        client_max_body_size: None,
        alias: None,
        try_files: None,
        gzip: Default::default(),
        sub_filter: Default::default(),
        concat: Default::default(),
        proxy_pass: None,
        proxy_timeout: Default::default(),
        keepalive_timeout: None,
        client_header_timeout: None,
        resolver: None,
        resolver_timeout: None,
        max_ranges: None,
        next_upstream: None,
        next_upstream_tries: None,
        next_upstream_timeout: None,
    }
}

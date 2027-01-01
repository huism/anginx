//! Server-name matching and selection tests: exact/wildcard/regex
//! priority, default_server, validation, strip_host_port, find_server
//! listener-group scoping.

use super::*;
use crate::config::{match_wildcard_names, parse_http, strip_host_port, ConfigError};

#[test]
fn server_name_exact_match_and_default() {
    let block = http_block(
        r#"
            server {
                listen 80;
                server_name first.example;
            }
            server {
                listen 80;
                server_name second.example;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.find_server(Some("second.example")).server_name,
        vec!["second.example"]
    );
    assert_eq!(
        cfg.find_server(Some("unknown.example")).server_name,
        vec!["first.example"],
        "未匹配 → 第一个 server（默认）"
    );
    assert_eq!(
        cfg.find_server(None).server_name,
        vec!["first.example"],
        "无 Host → 默认 server"
    );
}

/// Host port stripping (cf. ngx_http_validate_host's colon truncation).
#[test]
fn strip_host_port_rules() {
    assert_eq!(strip_host_port("example.com"), "example.com");
    assert_eq!(strip_host_port("example.com:8080"), "example.com");
    assert_eq!(strip_host_port("[::1]:8080"), "[::1]");
    assert_eq!(strip_host_port("[::1]"), "[::1]");
    assert_eq!(strip_host_port("example.com."), "example.com");
    assert_eq!(strip_host_port(""), "");
    assert_eq!(strip_host_port(":8080"), "");
}

/// Listener-scoped selection (mirrors ngx_http_find_virtual_server's
/// per-addr_conf virtual_names scoping — another listener's
/// server_name can never capture this connection).
#[test]
fn find_server_in_group_scopes_to_listener() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                server_name exact.test;
            }
            server {
                listen 8080;
            }
            server {
                listen 8081;
                server_name other.test;
            }
            server {
                listen 8080;
                server_name *.wild.test;
            }
            server {
                listen 8081;
                server_name ~^re\.test$;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    // the 8080 listener group [0, 1, 3]
    let g8080 = [0usize, 1, 3];
    assert_eq!(
        cfg.find_server_in_group(&g8080, Some("exact.test"), 1)
            .server_name,
        vec!["exact.test"],
        "精确命中"
    );
    assert_eq!(
        cfg.find_server_in_group(&g8080, Some("EXACT.TEST"), 1)
            .server_name,
        vec!["exact.test"],
        "大小写不敏感"
    );
    assert_eq!(
        cfg.find_server_in_group(&g8080, Some("x.wild.test"), 1)
            .server_name,
        vec!["*.wild.test"],
        "前导通配子域"
    );
    assert_eq!(
        cfg.find_server_in_group(&g8080, Some("wild.test"), 1)
            .server_name,
        vec!["*.wild.test"],
        "前导通配本体"
    );
    assert!(
        cfg.find_server_in_group(&g8080, Some("other.test"), 1)
            .server_name
            .is_empty(),
        "他监听器名不应命中（作用域外）→ 默认"
    );
    assert!(
        cfg.find_server_in_group(&g8080, None, 1)
            .server_name
            .is_empty(),
        "无 Host → 默认"
    );
    assert!(
        cfg.find_server_in_group(&g8080, Some(""), 1)
            .server_name
            .is_empty(),
        "空 Host → 默认"
    );
    // the 8081 listener group [2, 4]
    let g8081 = [2usize, 4];
    assert_eq!(
        cfg.find_server_in_group(&g8081, Some("other.test"), 2)
            .server_name,
        vec!["other.test"],
        "精确命中"
    );
    assert_eq!(
        cfg.find_server_in_group(&g8081, Some("re.test"), 2)
            .server_name,
        vec!["~^re\\.test$"],
        "正则命中"
    );
    assert_eq!(
        cfg.find_server_in_group(&g8081, Some("exact.test"), 2)
            .server_name,
        vec!["other.test"],
        "组外名 → 默认"
    );
}

/// server_name's `default_server` flag (mirrors
/// ngx_http_core_server_name token extraction + the ngx_http.c
/// 1305-1317 duplicate check): the flag stays out of the name
/// list; a duplicate for one address → EMERG.
#[test]
fn server_name_default_server_flag() {
    let block = http_block(
        r#"
            server {
                listen 80;
                server_name first.example;
            }
            server {
                listen 80;
                server_name second.example default_server;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.servers[0].server_name, vec!["first.example"]);
    assert!(!cfg.servers[0].default_server);
    assert_eq!(
        cfg.servers[1].server_name,
        vec!["second.example"],
        "标志非名字"
    );
    assert!(cfg.servers[1].default_server);

    // duplicate flag on the same address → config-time error (cf. "a duplicate default
    // server for %V")
    let block = http_block(
        r#"
            server {
                listen 80;
                server_name a.example default_server;
            }
            server {
                listen 80;
                server_name b.example default_server;
            }
        "#,
    );
    let e = parse_http(&block).unwrap_err();
    assert!(
        matches!(e, ConfigError::DuplicateDefaultServer(_)),
        "{:?}",
        e
    );

    // different addresses each carrying the flag → legal
    let block = http_block(
        r#"
            server {
                listen 8080;
                server_name a.example default_server;
            }
            server {
                listen 8081;
                server_name b.example default_server;
            }
        "#,
    );
    assert!(parse_http(&block).is_ok());
}

/// Full server_name matching semantics (mirrors
/// ngx_http_find_virtual_server + ngx_hash_find_combined):
/// exact > leading wildcard > trailing wildcard > regex >
/// default; case-insensitive.
#[test]
fn server_name_wildcard_regex_priority() {
    let block = http_block(
        r#"
            server {
                listen 80;
                server_name default.srv;
            }
            server {
                listen 80;
                server_name "*.wild.example";
            }
            server {
                listen 80;
                server_name "tail.*";
            }
            server {
                listen 80;
                server_name exact.wild.example;
            }
            server {
                listen 80;
                server_name "~^reg\.example$";
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let names = |h: &str| cfg.find_server(Some(h)).server_name.clone();

    // exact beats wildcard (same suffix)
    assert_eq!(names("exact.wild.example"), vec!["exact.wild.example"]);
    // leading wildcard: subdomain match + self match (cf. the wc_head "both" bit)
    assert_eq!(names("www.wild.example"), vec!["*.wild.example"]);
    assert_eq!(names("a.b.wild.example"), vec!["*.wild.example"]);
    assert_eq!(names("wild.example"), vec!["*.wild.example"]);
    // trailing wildcard: at least one trailing label
    assert_eq!(names("tail.anything"), vec!["tail.*"]);
    assert_eq!(
        names("tail"),
        vec!["default.srv"],
        "尾通配不匹配裸前缀（对照 ngx_hash_find_wc_tail i==len → NULL）"
    );
    // regex (declaration order; anchored pattern)
    assert_eq!(names("reg.example"), vec![r"~^reg\.example$"]);
    assert_eq!(names("xreg.example"), vec!["default.srv"], "锚定不匹配");
    // case-insensitive (cf. ngx_strlow)
    assert_eq!(names("WWW.WILD.EXAMPLE"), vec!["*.wild.example"]);
    assert_eq!(names("Exact.Wild.Example"), vec!["exact.wild.example"]);
    // no match → default (first)
    assert_eq!(names("nope.other"), vec!["default.srv"]);
}

/// server_name config-time validation (mirrors
/// ngx_http_core_server_name EMERG): a leading `*` requires
/// `*.` and len ≥ 3; a leading `.` requires len ≥ 2; a `~`
/// regex must be non-empty and compilable.
#[test]
fn server_name_validation() {
    let ok = |names: &str| {
        let block = format!(
            "server {{ listen 80; server_name {names}; }}\n\
                 server {{ listen 80; }}"
        );
        parse_http(&http_block(&block))
    };
    assert!(ok("*.example").is_ok(), "`*.example` 合法");
    assert!(ok("example.*").is_ok(), "`example.*` 合法");
    assert!(ok("~^www\\.").is_ok(), "合法正则");
    assert!(ok("~(WwW)\\.").is_ok(), "含大写 → caseless 编译");
    // illegal: leading * but the next char is not .
    assert!(matches!(
        ok("*example"),
        Err(ConfigError::ServerNameInvalid(_))
    ));
    // illegal: bare *
    assert!(matches!(ok("*"), Err(ConfigError::ServerNameInvalid(_))));
    // illegal: bare . (len < 2 — cf. nginx rejecting only len<2; ".example" is legal)
    assert!(matches!(ok("."), Err(ConfigError::ServerNameInvalid(_))));
    assert!(ok(".example").is_ok(), "`.example` 合法（len ≥ 2）");
    // illegal: empty regex / uncompilable regex
    assert!(matches!(ok("~"), Err(ConfigError::ServerNameInvalid(_))));
    assert!(matches!(ok("~(["), Err(ConfigError::ServerNameInvalid(_))));
}

#[test]
fn no_server_error() {
    let block = http_block("keepalive_timeout 65;");
    assert_eq!(parse_http(&block), Err(ConfigError::NoServer));
}

/// match_wildcard_names (mirrors the ngx_hash_find_combined
/// order + wc_head/wc_tail semantics): exact first; leading
/// wildcard longest-suffix first; trailing wildcard
/// longest-prefix first; no hit → None.
#[test]
fn match_wildcard_names_semantics() {
    let n = |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };
    let lists: Vec<Vec<String>> = vec![
        n(&["exact.local"]),
        n(&["*.com"]),
        n(&["*.example.com"]),
        n(&["*.sub.deep.local"]),
        n(&["tailwild.*"]),
        n(&["a.b.*"]),
    ];
    let refs: Vec<&[String]> = lists.iter().map(|v| v.as_slice()).collect();

    // exact beats wildcard
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "exact.local"),
        Some(0)
    );
    // longest suffix wins: x.sub.deep.local → *.sub.deep.local(3) rather than
    // a short suffix like *.example.com (cf. the wc_head chain)
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "x.sub.deep.local"),
        Some(3)
    );
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "x.deep.local"),
        None,
        "无通配命中"
    );
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "a.b.c.example.com"),
        Some(2)
    );
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "y.com"),
        Some(1),
        "*.com 匹配裸后缀 y.com"
    );
    // trailing wildcard: longest prefix wins (a.b.* beats tailwild.*? different prefixes match separately)
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "tailwild.example"),
        Some(4)
    );
    assert_eq!(match_wildcard_names(refs.iter().copied(), "a.b.c"), Some(5));
    // case-insensitive
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "EXACT.LOCAL"),
        Some(0)
    );
    assert_eq!(
        match_wildcard_names(refs.iter().copied(), "X.SUB.DEEP.LOCAL"),
        Some(3)
    );
    // no hit
    assert_eq!(match_wildcard_names(refs.iter().copied(), "nope.org"), None);
    // trailing wildcard requires at least one trailing label (cf. wc_tail i==len → NULL)
    let only: Vec<Vec<String>> = vec![n(&["prefix.*"])];
    let refs2: Vec<&[String]> = only.iter().map(|v| v.as_slice()).collect();
    assert_eq!(match_wildcard_names(refs2.iter().copied(), "prefix"), None);
    assert_eq!(
        match_wildcard_names(refs2.iter().copied(), "prefix.x"),
        Some(0)
    );
    // mixed-case configured names (ASCII ci comparison — cf. ngx_strlow)
    let mixed: Vec<Vec<String>> = vec![n(&["*.COM"]), n(&["A.B.*"])];
    let mrefs: Vec<&[String]> = mixed.iter().map(|v| v.as_slice()).collect();
    assert_eq!(
        match_wildcard_names(mrefs.iter().copied(), "y.com"),
        Some(0),
        "*.COM 大小写不敏感匹配 y.com"
    );
    assert_eq!(
        match_wildcard_names(mrefs.iter().copied(), "a.b.c"),
        Some(1),
        "A.B.* 大小写不敏感匹配 a.b.c"
    );
    assert_eq!(
        match_wildcard_names(mrefs.iter().copied(), "y.COM"),
        Some(0)
    );
}

//! FastCGI directive tests: pass/param forms and errors,
//! split_path_info, index, timeouts, keep_conn, variable validation,
//! server-vs-location inheritance.

use super::*;
use crate::config::{
    parse_fastcgi_param, parse_fastcgi_pass, parse_fastcgi_split_path_info, parse_http,
    CompiledRegex, ConfigError,
};

#[test]
fn fastcgi_pass_forms_and_errors() {
    // valid IPv4 literal
    let d = dir("fastcgi_pass", &["127.0.0.1:9000"]);
    assert_eq!(parse_fastcgi_pass(&d).unwrap(), "127.0.0.1:9000");
    // bracketed IPv6 tolerated (v1 target set: IP literals only)
    let d = dir("fastcgi_pass", &["[::1]:9000"]);
    assert_eq!(parse_fastcgi_pass(&d).unwrap(), "[::1]:9000");
    // URI part rejected (cf. the vendor's addr-only target)
    let d = dir("fastcgi_pass", &["127.0.0.1:9000/uri"]);
    assert!(matches!(
        parse_fastcgi_pass(&d),
        Err(ConfigError::LocationInvalid(_))
    ));
    // missing port
    let d = dir("fastcgi_pass", &["127.0.0.1"]);
    assert!(matches!(
        parse_fastcgi_pass(&d),
        Err(ConfigError::LocationInvalid(_))
    ));
    // hostname (non-IP) rejected in v1
    let d = dir("fastcgi_pass", &["backend:9000"]);
    assert!(matches!(
        parse_fastcgi_pass(&d),
        Err(ConfigError::LocationInvalid(_))
    ));
    // unix-socket target accepted (cf. the vendor's unix family)
    let d = dir("fastcgi_pass", &["unix:/run/php-fpm.sock"]);
    assert_eq!(
        parse_fastcgi_pass(&d).unwrap(),
        "unix:/run/php-fpm.sock",
        "unix 路径原样存储（请求期解析）"
    );
    // unix: with an empty path rejected
    let d = dir("fastcgi_pass", &["unix:"]);
    assert!(matches!(
        parse_fastcgi_pass(&d),
        Err(ConfigError::LocationInvalid(_))
    ));
    // missing argument
    let d = dir("fastcgi_pass", &[]);
    assert!(matches!(
        parse_fastcgi_pass(&d),
        Err(ConfigError::LocationNoBlockArg(_))
    ));
}

#[test]
fn fastcgi_param_forms_and_errors() {
    let d = dir("fastcgi_param", &["SCRIPT_FILENAME", "/srv/app/index.php"]);
    assert_eq!(
        parse_fastcgi_param(&d).unwrap(),
        (
            "SCRIPT_FILENAME".to_string(),
            "/srv/app/index.php".to_string()
        )
    );
    // missing value
    let d = dir("fastcgi_param", &["ONLY_NAME"]);
    assert!(matches!(
        parse_fastcgi_param(&d),
        Err(ConfigError::LocationInvalid(_))
    ));
    // empty name / value
    let d = dir("fastcgi_param", &["", "v"]);
    assert!(matches!(
        parse_fastcgi_param(&d),
        Err(ConfigError::LocationInvalid(_))
    ));
}

#[test]
fn fastcgi_split_path_info_forms_and_errors() {
    let d = dir("fastcgi_split_path_info", &["^(.+\\.php)(/.+)$"]);
    let rx = parse_fastcgi_split_path_info(&d).unwrap();
    // capture semantics: group 1 = script name, group 2 = path info
    // (group 0 excluded — cf. ngx_http_fastcgi_split's captures[])
    let caps = rx.captures("/index.php/about").unwrap();
    assert_eq!(caps[0].as_deref(), Some("/index.php"));
    assert_eq!(caps[1].as_deref(), Some("/about"));
    // optional group 2 not participating → None (no path info)
    let rx2 = CompiledRegex::new("^(.+\\.php)$", false).unwrap();
    let caps2 = rx2.captures("/index.php").unwrap();
    assert_eq!(caps2[0].as_deref(), Some("/index.php"));
    assert_eq!(caps2.len(), 1);
    // invalid regex → config-time error (cf. PCRE compile EMERG)
    let d = dir("fastcgi_split_path_info", &["([unclosed"]);
    assert!(parse_fastcgi_split_path_info(&d).is_err());
}

/// `fastcgi_index` parse + location-over-server inheritance (cf. the
/// vendor's raw string slot merged through the loc_conf chain — the
/// value appends to a script whose URI ends with '/', see
/// $fastcgi_script_name).
#[test]
fn fastcgi_index_parse_and_inheritance() {
    let block = http_block(
        r#"
            server {
                listen 80;
                fastcgi_index default-index.php;

                location /php {
                    fastcgi_index index.php;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(s.fastcgi.index.as_deref(), Some("default-index.php"));
    let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
    assert_eq!(
        s.effective_fastcgi_index(Some(loc("/php"))),
        Some("index.php")
    );
    assert_eq!(
        s.effective_fastcgi_index(None),
        Some("default-index.php"),
        "无 location → server 值"
    );
    // unset → None（无追加）
    let cfg2 = parse_http(&http_block("server { listen 80; }")).unwrap();
    assert_eq!(cfg2.servers[0].effective_fastcgi_index(None), None);
}

/// FastCGI phase-timeout directives (parse + per-directive location
/// inheritance — mirrors the proxy trio; unset phases → 60s).
#[test]
fn fastcgi_timeouts_parse_and_inheritance() {
    let block = http_block(
        r#"
            server {
                listen 80;
                fastcgi_connect_timeout 30s;
                fastcgi_read_timeout 90s;

                location /php {
                    fastcgi_send_timeout 5s;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
    let t = s.effective_fastcgi_timeouts(Some(loc("/php")));
    assert_eq!(t.connect, Duration::from_secs(30), "server 级");
    assert_eq!(t.read, Duration::from_secs(90), "server 级");
    assert_eq!(t.send, Duration::from_secs(5), "location 覆盖");
    let t2 = s.effective_fastcgi_timeouts(None);
    assert_eq!(t2.send, Duration::from_secs(60), "未配置 → 60s 缺省");
}

/// `fastcgi_keep_conn` parses as a boolean flag and inherits
/// location → server (cf. the vendor's ngx_http_fastcgi_module
/// keep_conn conf flag); unset defaults to off.
#[test]
fn fastcgi_keep_conn_parse_and_inheritance() {
    let block = http_block(
        r#"
            server {
                listen 80;
                fastcgi_keep_conn on;

                location /php {
                }
                location /noremote {
                    fastcgi_keep_conn off;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
    assert!(
        s.effective_fastcgi_keep_conn(Some(loc("/php"))),
        "server 级 on → location 继承"
    );
    assert!(
        !s.effective_fastcgi_keep_conn(Some(loc("/noremote"))),
        "location 覆盖 off"
    );
    assert!(
        s.effective_fastcgi_keep_conn(None),
        "server 级显式 on，无 location 时仍为 on"
    );
    // A server with nothing set defaults to off.
    let block2 = http_block(
        r#"
            server {
                listen 80;
            }
        "#,
    );
    let cfg2 = parse_http(&block2).unwrap();
    assert!(
        !cfg2.servers[0].effective_fastcgi_keep_conn(None),
        "未配置 → 缺省 off"
    );
}

/// fastcgi_param values support variables (cf. the vendor compiling
/// each value through ngx_http_script_compile): a known variable
/// parses (the value is stored raw — expanded at request time); an
/// unknown one is a config-time error.
#[test]
fn fastcgi_param_variable_validation() {
    let block = http_block(
        r#"
            server {
                listen 80;
                fastcgi_pass 127.0.0.1:9000;
                fastcgi_param X-Forwarded-For $remote_addr;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.servers[0].fastcgi.params[0].1, "$remote_addr",
        "值原样存储（请求期展开）"
    );
    let block = http_block(
        r#"
            server {
                listen 80;
                fastcgi_pass 127.0.0.1:9000;
                fastcgi_param X-Bogus $no_such_var;
            }
        "#,
    );
    let e = parse_http(&block).unwrap_err();
    assert!(
        matches!(e, ConfigError::LocationInvalid(_)) && e.to_string().contains("no_such_var"),
        "{e:?}"
    );
}

#[test]
fn fastcgi_inheritance_server_vs_location() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                fastcgi_pass 127.0.0.1:9000;
                fastcgi_param SERVER_SOFTWARE anginx;
                fastcgi_split_path_info ^(.+\.php)(/.+)$;

                location /php {
                    fastcgi_pass 127.0.0.1:9001;
                    fastcgi_param PHP_VALUE x=1;
                }

                location /plain {
                    root /srv;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();

    // pass: location overrides server
    assert_eq!(
        s.effective_fastcgi_pass(Some(loc("/php"))),
        Some("127.0.0.1:9001")
    );
    assert_eq!(
        s.effective_fastcgi_pass(Some(loc("/plain"))),
        Some("127.0.0.1:9000")
    );
    // params: server entries first, location entries appended
    let params = s.effective_fastcgi_params(Some(loc("/php")));
    assert_eq!(
        params,
        vec![
            ("SERVER_SOFTWARE".to_string(), "anginx".to_string()),
            ("PHP_VALUE".to_string(), "x=1".to_string()),
        ]
    );
    // split: inherited from server when the location sets none
    assert!(s.effective_fastcgi_split(Some(loc("/plain"))).is_some());
    assert!(s.effective_fastcgi_split(None).is_some());
    assert!(s.effective_fastcgi_split(Some(loc("/php"))).is_some());
}

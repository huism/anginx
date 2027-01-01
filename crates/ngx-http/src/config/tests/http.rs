//! Http-level resolution tests: timeout/location inheritance,
//! longest-prefix and find_location selection, regex-location proxy
//! behavior.

use super::*;
use crate::config::{parse_http, LocationKind};

#[test]
fn location_inheritance() {
    let block = http_block(
        r#"
            server {
                listen 80;
                root /srv;
                index a.html b.html;
                location /x {
                    root /other;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = cfg.find_location(s, "/x/y").unwrap();
    assert_eq!(s.effective_root(Some(loc)), Path::new("/other"));
    assert_eq!(
        s.effective_index(Some(loc)),
        vec!["a.html", "b.html"],
        "index 未覆盖 → 继承 server"
    );
}

#[test]
fn longest_prefix_wins() {
    let block = http_block(
        r#"
            server {
                listen 80;
                location / { root /a; }
                location /api { root /b; }
                location /api/v2 { root /c; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(
        cfg.find_location(s, "/api/v2/x").unwrap().prefix,
        "/api/v2",
        "最长前缀优先"
    );
    assert_eq!(cfg.find_location(s, "/api/x").unwrap().prefix, "/api");
    assert_eq!(cfg.find_location(s, "/other").unwrap().prefix, "/");
}

/// keepalive_timeout three-level inheritance (mirrors
/// ngx_conf_merge: location → server → http; all unset →
/// default 75s).
#[test]
fn keepalive_timeout_inheritance() {
    let block = http_block(
        r#"
            keepalive_timeout 60;
            server {
                listen 80;
                keepalive_timeout 30;
                location /l { keepalive_timeout 10; }
                location /s { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc_l = cfg.find_location(s, "/l/x").unwrap();
    let loc_s = cfg.find_location(s, "/s/x").unwrap();
    assert_eq!(
        cfg.effective_keepalive_timeout(s, Some(loc_l)),
        Duration::from_secs(10),
        "location 级优先"
    );
    assert_eq!(
        cfg.effective_keepalive_timeout(s, Some(loc_s)),
        Duration::from_secs(30),
        "server 级覆盖 http"
    );
    assert_eq!(
        cfg.effective_keepalive_timeout(s, None),
        Duration::from_secs(30)
    );
    // all unconfigured → default 75s (cf. the nginx NGX_HTTP_KEEPALIVE_TIMEOUT)
    let block2 = http_block("server { listen 80; }");
    let cfg2 = parse_http(&block2).unwrap();
    assert_eq!(
        cfg2.effective_keepalive_timeout(&cfg2.servers[0], None),
        Duration::from_secs(75)
    );
}

/// client_header_timeout three-level inheritance (mirrors
/// ngx_conf_merge: location → server → http; all unset → default
/// **60s** — the ngx_http_core_module.c:3497 merge default).
#[test]
fn client_header_timeout_inheritance() {
    let block = http_block(
        r#"
            client_header_timeout 60;
            server {
                listen 80;
                client_header_timeout 15;
                location /l { client_header_timeout 2; }
                location /s { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc_l = cfg.find_location(s, "/l/x").unwrap();
    let loc_s = cfg.find_location(s, "/s/x").unwrap();
    assert_eq!(
        cfg.effective_client_header_timeout(s, Some(loc_l)),
        Duration::from_secs(2),
        "location 级优先"
    );
    assert_eq!(
        cfg.effective_client_header_timeout(s, Some(loc_s)),
        Duration::from_secs(15),
        "server 级覆盖 http"
    );
    assert_eq!(
        cfg.effective_client_header_timeout(s, None),
        Duration::from_secs(15)
    );
    // all unconfigured → default 60s (cf. ngx_http_core_module.c:3497)
    let block2 = http_block("server { listen 80; }");
    let cfg2 = parse_http(&block2).unwrap();
    assert_eq!(
        cfg2.effective_client_header_timeout(&cfg2.servers[0], None),
        Duration::from_secs(60)
    );
}

/// location selection algorithm (mirrors
/// ngx_http_core_find_location: exact > ^~ prefix (skipping
/// regexes) > first regex in declaration order > longest
/// prefix)
#[test]
fn find_location_selection() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                location / { }
                location /dir/ { }
                location = /exact { }
                location ^~ /priv/ { }
                location ~ \.php$ { }
                location ~ img$ { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let find = |uri: &str| {
        cfg.find_location(&cfg.servers[0], uri)
            .map(|l| l.prefix.clone())
    };
    // exact wins immediately
    assert_eq!(find("/exact").as_deref(), Some("/exact"));
    // ^~ longest prefix skips regex (cf. noregex)
    assert_eq!(find("/priv/a.php").as_deref(), Some("/priv/"));
    // first regex hit in declaration order (\.php$ before img$)
    assert_eq!(find("/a.php").as_deref(), Some(r"\.php$"));
    assert_eq!(find("/b.img").as_deref(), Some("img$"));
    // regex beats plain prefix (without a prefix ^~)
    assert_eq!(find("/dir/x.php").as_deref(), Some(r"\.php$"));
    // no regex hit → longest prefix
    assert_eq!(find("/dir/x").as_deref(), Some("/dir/"));
    assert_eq!(find("/other").as_deref(), Some("/"));
}

/// ~* case-insensitive matching
#[test]
fn find_location_case_insensitive() {
    let block = http_block("server { listen 8080; location ~* PNG$ { } location / { } }");
    let cfg = parse_http(&block).unwrap();
    let find = |uri: &str| {
        cfg.find_location(&cfg.servers[0], uri)
            .map(|l| l.prefix.clone())
    };
    assert_eq!(find("/a.png").as_deref(), Some("PNG$"));
    assert_eq!(find("/a.PNG").as_deref(), Some("PNG$"));
    // cf.: ~ is case-sensitive
    let block = http_block("server { listen 8080; location ~ PNG$ { } location / { } }");
    let cfg = parse_http(&block).unwrap();
    let find = |uri: &str| {
        cfg.find_location(&cfg.servers[0], uri)
            .map(|l| l.prefix.clone())
    };
    assert_eq!(find("/a.png").as_deref(), Some("/"));
    assert_eq!(find("/a.PNG").as_deref(), Some("PNG$"));
}

/// regex-location proxy_pass without a URI part: full uri
/// pass-through (mirrors loc_len=0 semantics — the replacement
/// branch is unreachable, parsing is legal)
#[test]
fn regex_location_proxy_no_uri_ok() {
    let block =
        http_block("server { listen 8080; location ~ /x$ { proxy_pass http://127.0.0.1:9; } }");
    let cfg = parse_http(&block).unwrap();
    let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
    assert_eq!(loc.kind, LocationKind::Regex);
    assert!(loc.proxy_pass.as_ref().unwrap().uri.is_none());
}

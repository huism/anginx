//! Proxy/upstream/resolver directive tests: proxy_pass forms and
//! inheritance, next_upstream flags, algorithms, health params,
//! timeouts, intercept-errors, resolver.

use super::*;
use crate::config::{
    parse_http, ConfigError, ProxyPassConfig, DEFAULT_PROXY_TIMEOUT, FT_ERROR, FT_HTTP_429,
    FT_HTTP_502, FT_TIMEOUT,
};

/// proxy_next_upstream directive group (mirrors
/// ngx_http_upstream_module: FT bit accumulation + off clearing;
/// tries/timeout three-level inheritance; invalid values error).
#[test]
fn proxy_next_upstream_directive_group() {
    // default error|timeout (cf. the nginx documented default)
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let p = cfg.effective_next_upstream(s, None);
    assert_eq!(p.flags, FT_ERROR | FT_TIMEOUT);
    assert_eq!(p.tries, 0);
    assert_eq!(p.timeout, Duration::ZERO);

    // http-level accumulation (OR-stacked onto the default)
    let block = http_block("proxy_next_upstream http_502; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(
        cfg.effective_next_upstream(s, None).flags,
        FT_ERROR | FT_TIMEOUT | FT_HTTP_502
    );

    // http_429 token (cf. the ngx_http_proxy_next_upstream_masks table)
    let block = http_block("proxy_next_upstream http_429; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(
        cfg.effective_next_upstream(s, None).flags,
        FT_ERROR | FT_TIMEOUT | FT_HTTP_429
    );

    // off → cleared (cf. the ngx_http_upstream off branch)
    let block = http_block("proxy_next_upstream off; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(cfg.effective_next_upstream(s, None).flags, 0);

    // tries/timeout + server-level inheritance
    let block = http_block(
        r#"
            proxy_next_upstream_tries 3;
            proxy_next_upstream_timeout 5s;
            server {
                listen 80;
                location /a { }
                location /b { proxy_next_upstream_tries 1; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let a = cfg.find_location(s, "/a/x").unwrap();
    let b = cfg.find_location(s, "/b/x").unwrap();
    let pa = cfg.effective_next_upstream(s, Some(a));
    assert_eq!(pa.tries, 3, "location 继承 http");
    assert_eq!(pa.timeout, Duration::from_secs(5));
    let pb = cfg.effective_next_upstream(s, Some(b));
    assert_eq!(pb.tries, 1, "location 覆盖");

    // illegal value → config-time error
    let block = http_block("proxy_next_upstream bogus; server { listen 80; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::UpstreamInvalid(_)), "{:?}", e);
}

/// Scheduling algorithm method directives (mirrors
/// ngx_http_upstream_*_module: least_conn/ip_hash/hash/random;
/// duplicate method directives error).
#[test]
fn upstream_algorithm_directives() {
    use crate::config::UpstreamAlgorithm;
    // default weighted round-robin
    let block = http_block(
        r#"
            server { listen 80; }
            upstream g1 { server 10.0.0.1:80; }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.upstreams[0].algorithm,
        UpstreamAlgorithm::WeightedRoundRobin
    );

    // each method directive
    for (src_alg, expect) in [
        ("least_conn", UpstreamAlgorithm::LeastConn),
        ("ip_hash", UpstreamAlgorithm::IpHash),
        ("random", UpstreamAlgorithm::Random),
    ] {
        let block = http_block(&format!(
            "server {{ listen 80; }}\nupstream g {{ {}; server 10.0.0.1:80; }}",
            src_alg
        ));
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.upstreams[0].algorithm, expect, "{}", src_alg);
    }

    // hash key (the consistent parameter is parsed but does not affect the key — ketama deviation)
    let block = http_block(
        "server { listen 80; }\nupstream g { hash $request_uri consistent; server 10.0.0.1:80; }",
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.upstreams[0].algorithm,
        UpstreamAlgorithm::Hash {
            key: "$request_uri".into()
        }
    );

    // duplicate method directive → error (cf. each module's duplicate rejection)
    let block = http_block(
        "server { listen 80; }\nupstream g { least_conn; ip_hash; server 10.0.0.1:80; }",
    );
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::UpstreamInvalid(_)), "{:?}", e);
}

/// upstream server health parameters (mirrors
/// ngx_http_upstream_round_robin 405-406 defaults: max_fails=1 /
/// fail_timeout=10s; the down flag).
#[test]
fn upstream_server_health_params() {
    let block = http_block(
        r#"
            server {
                listen 80;
            }
            upstream grp {
                server 10.0.0.1:8001 max_fails=3 fail_timeout=5s;
                server 10.0.0.2:8002 down;
                server 10.0.0.3:8003;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let u = &cfg.upstreams[0];
    assert_eq!(u.servers[0].max_fails, 3);
    assert_eq!(u.servers[0].fail_timeout, Duration::from_secs(5));
    assert!(!u.servers[0].down);
    assert!(u.servers[1].down);
    assert_eq!(u.servers[2].max_fails, 1, "缺省 max_fails=1");
    assert_eq!(
        u.servers[2].fail_timeout,
        Duration::from_secs(10),
        "缺省 10s"
    );
}

/// resolver directive group (mirrors ngx_http_core_module
/// resolver + ngx_resolver_create parameter scanning):
/// address/port/valid/ipv6 parsing, three-level inheritance,
/// duplicate errors, invalid-parameter errors.
#[test]
fn resolver_directive_group() {
    // default: no resolver; resolver_timeout defaults to 30s (cf.
    // the ngx_conf_set_msec_slot 30000ms initial value)
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert!(cfg.resolver.is_none());
    let s = &cfg.servers[0];
    assert_eq!(cfg.effective_resolver(s, None), None);
    assert_eq!(
        cfg.effective_resolver_timeout(s, None),
        std::time::Duration::from_secs(30)
    );

    // http level: multi-address + valid + ipv6 parameters
    let block =
        http_block("resolver 127.0.0.1 10.0.0.2:5353 valid=60s ipv6=off; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let r = cfg.resolver.as_ref().unwrap();
    assert_eq!(r.servers.len(), 2);
    assert_eq!(r.servers[0].addr.to_string(), "127.0.0.1");
    assert_eq!(r.servers[0].port, 53, "缺省端口 53");
    assert_eq!(r.servers[1].port, 5353);
    assert_eq!(r.valid, Some(std::time::Duration::from_secs(60)));
    assert!(!r.ipv6 && r.ipv4, "ipv6=off → 仅 A 查询");

    // server-level override + location inheritance (cf. ngx_conf_merge)
    let block = http_block(
        r#"
            server {
                listen 80;
                resolver 192.0.2.53 valid=30s;
                resolver_timeout 10s;
                location /a { }
                location /b { resolver 198.51.100.53; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let a = cfg.find_location(s, "/a/x").unwrap();
    let b = cfg.find_location(s, "/b/x").unwrap();
    let ra = cfg.effective_resolver(s, Some(a)).unwrap();
    assert_eq!(
        ra.servers[0].addr.to_string(),
        "192.0.2.53",
        "location 继承 server"
    );
    assert_eq!(
        cfg.effective_resolver_timeout(s, Some(a)),
        std::time::Duration::from_secs(10)
    );
    let rb = cfg.effective_resolver(s, Some(b)).unwrap();
    assert_eq!(
        rb.servers[0].addr.to_string(),
        "198.51.100.53",
        "location 覆盖"
    );

    // bracketed IPv6 form [::1]:5353
    let block = http_block("resolver [::1]:5353; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let r = cfg.resolver.unwrap();
    assert_eq!(r.servers[0].addr.to_string(), "::1");
    assert_eq!(r.servers[0].port, 5353);

    // duplicate → error (cf. the ngx_http_core_resolver "is duplicate")
    let block = http_block("resolver 127.0.0.1; resolver 10.0.0.1; server { listen 80; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::ResolverDuplicate), "{:?}", e);
    let block = http_block("server { listen 80; resolver 127.0.0.1; resolver 10.0.0.1; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::ResolverDuplicate), "{:?}", e);

    // illegal parameter / address → config-time error (cf. the EMERG "invalid
    // parameter" / ngx_parse_url failure path)
    let block = http_block("resolver 127.0.0.1 ipv6=yes; server { listen 80; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::ResolverInvalidParam(_)), "{:?}", e);
    let block = http_block("resolver 127.0.0.1 ipv4=off ipv6=off; server { listen 80; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::ResolverInvalidParam(_)), "{:?}", e);
    let block = http_block("resolver not-an-ip; server { listen 80; }");
    let e = parse_http(&block).unwrap_err();
    assert!(
        matches!(e, ConfigError::ResolverAddressInvalid(_)),
        "{:?}",
        e
    );
}

/// proxy_intercept_errors registered directive: three-level parse +
/// the default off (mirrors the ngx_http_proxy_module merge default).
#[test]
fn proxy_intercept_errors_directive() {
    let block = http_block("server { listen 80; proxy_intercept_errors on; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.servers[0].proxy_intercept_errors, Some(true));
    let block2 = http_block("proxy_intercept_errors off;\nserver { listen 80; }");
    let cfg2 = parse_http(&block2).unwrap();
    assert_eq!(cfg2.proxy_intercept_errors, Some(false));
    let bad = http_block("proxy_intercept_errors abc;\nserver { listen 80; }");
    assert!(parse_http(&bad).is_err());
}

/// proxy_intercept_errors three-level inheritance (location →
/// server → http; all unset → default off).
#[test]
fn proxy_intercept_errors_inheritance() {
    let block = http_block(
        r#"
            proxy_intercept_errors on;
            server {
                listen 80;
                location /a { proxy_intercept_errors off; }
                location /b { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc_a = cfg.find_location(s, "/a/x").unwrap();
    let loc_b = cfg.find_location(s, "/b/x").unwrap();
    assert!(
        !cfg.effective_proxy_intercept_errors(s, Some(loc_a)),
        "location 级 off 覆盖 http 级 on"
    );
    assert!(
        cfg.effective_proxy_intercept_errors(s, Some(loc_b)),
        "http 级 on 被继承"
    );
    // all unconfigured → default off (the ngx_http_proxy_module.c:3943 merge default)
    let block2 = http_block("server { listen 80; }");
    let cfg2 = parse_http(&block2).unwrap();
    assert!(!cfg2.effective_proxy_intercept_errors(&cfg2.servers[0], None));
}

#[test]
fn proxy_pass_basic_forms() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                location /api { proxy_pass http://backend:9000; }
                location /v2 { proxy_pass http://127.0.0.1:9001/v2/; }
                location /bare { proxy_pass http://upstream.local; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
    assert_eq!(
        loc("/api").proxy_pass,
        Some(ProxyPassConfig {
            host: "backend".into(),
            port: 9000,
            uri: None,
        })
    );
    assert_eq!(
        loc("/v2").proxy_pass,
        Some(ProxyPassConfig {
            host: "127.0.0.1".into(),
            port: 9001,
            uri: Some("/v2/".into()),
        })
    );
    // no port → default 80 (cf. ngx_parse_url)
    assert_eq!(
        loc("/bare").proxy_pass,
        Some(ProxyPassConfig {
            host: "upstream.local".into(),
            port: 80,
            uri: None,
        })
    );
}

#[test]
fn proxy_pass_ipv6_and_server_level() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                proxy_pass http://[::1]:8081;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.servers[0].proxy_pass,
        Some(ProxyPassConfig {
            host: "::1".into(),
            port: 8081,
            uri: None,
        })
    );
    assert!(cfg.servers[0].effective_proxy_pass(None).is_some());
}

#[test]
fn proxy_pass_inheritance() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                proxy_pass http://server-level:8000;
                location /a { proxy_pass http://loc-level:8001; }
                location /b { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc_a = s.locations.iter().find(|l| l.prefix == "/a").unwrap();
    let loc_b = s.locations.iter().find(|l| l.prefix == "/b").unwrap();
    // location overrides server
    assert_eq!(
        s.effective_proxy_pass(Some(loc_a)).unwrap().host,
        "loc-level"
    );
    // location unconfigured → inherit server (cf. the merge semantics)
    assert_eq!(
        s.effective_proxy_pass(Some(loc_b)).unwrap().host,
        "server-level"
    );
    assert_eq!(s.effective_proxy_pass(None).unwrap().host, "server-level");
}

#[test]
fn proxy_pass_invalid_forms() {
    // https unsupported (needs a TLS upstream)
    let block = http_block("server { listen 80; location /a { proxy_pass https://b/; } }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::ProxyPassInvalid(_))
    ));
    // unknown scheme
    let block = http_block("server { listen 80; location /a { proxy_pass ftp://b/; } }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::ProxyPassInvalid(_))
    ));
    // illegal port (split_hostport → AddressInvalid)
    let block = http_block("server { listen 80; location /a { proxy_pass http://b:xxx/; } }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::AddressInvalid(_))
    ));
    // empty host (empty hostport → ProxyPassInvalid pre-check)
    let block = http_block("server { listen 80; location /a { proxy_pass http:///x; } }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::ProxyPassInvalid(_))
    ));
}

#[test]
fn upstream_block_parsing() {
    let block = http_block(
        r#"
            upstream backend {
                server 127.0.0.1:8080;
                server 10.0.0.2:80 weight=3;
                server [::1];
            }
            server {
                listen 8080;
                location /api { proxy_pass http://backend; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.upstreams.len(), 1);
    let u = &cfg.upstreams[0];
    assert_eq!(u.name, "backend");
    assert_eq!(u.servers.len(), 3);
    assert_eq!(u.servers[0].host, "127.0.0.1");
    assert_eq!(u.servers[0].port, 8080);
    assert_eq!(u.servers[0].weight, 1);
    assert_eq!(u.servers[1].weight, 3);
    assert_eq!(u.servers[2].host, "::1");
    assert_eq!(u.servers[2].port, 80);
    // keepalive default 0 (cf. nginx requiring explicit configuration)
    assert_eq!(u.keepalive, 0);
    // group-name lookup
    assert_eq!(cfg.find_upstream("backend"), Some(0));
    assert_eq!(cfg.find_upstream("other"), None);
}

#[test]
fn proxy_timeout_directives_and_inheritance() {
    let block = http_block(
        r#"
            server {
                listen 80;
                proxy_connect_timeout 5s;
                proxy_read_timeout 30s;
                location /a { proxy_pass http://b/; proxy_read_timeout 100ms; }
                location /c { proxy_pass http://d/; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = |pfx: &str| s.locations.iter().find(|l| l.prefix == pfx).unwrap();
    // location overrides server (per-directive inheritance)
    let ta = s.effective_proxy_timeouts(Some(loc("/a")));
    assert_eq!(ta.connect, Duration::from_secs(5));
    assert_eq!(ta.read, Duration::from_millis(100));
    assert_eq!(ta.send, DEFAULT_PROXY_TIMEOUT);
    // location-unconfigured fields → inherit server
    let tc = s.effective_proxy_timeouts(Some(loc("/c")));
    assert_eq!(tc.read, Duration::from_secs(30));
    // no location → inherit server-level directives
    let td = s.effective_proxy_timeouts(None);
    assert_eq!(td.connect, Duration::from_secs(5));
    assert_eq!(td.read, Duration::from_secs(30));
    assert_eq!(td.send, DEFAULT_PROXY_TIMEOUT);
}

#[test]
fn upstream_invalid_forms() {
    // no block
    let block = http_block("upstream x; server { listen 80; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::UpstreamNoBlock)
    ));
    // empty group (no server)
    let block = http_block("upstream x { } server { listen 80; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::UpstreamInvalid(_))
    ));
    // weight=0 / illegal
    let block = http_block("upstream x { server 1.2.3.4:80 weight=0; } server { listen 80; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::UpstreamInvalid(_))
    ));
    let block = http_block("upstream x { server 1.2.3.4:80 weight=abc; } server { listen 80; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::UpstreamInvalid(_))
    ));
    // illegal address port
    let block = http_block("upstream x { server 1.2.3.4:xxx; } server { listen 80; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::AddressInvalid(_))
    ));
}

#[test]
fn proxy_pass_uri_variables() {
    // legal variable-URI form (cf. the proxy_pass docs: the URI supports variables)
    let block = http_block("server { listen 127.0.0.1:80; proxy_pass http://backend/$uri?$args; }");
    let cfg = parse_http(&block).unwrap();
    let pp = cfg.servers[0].proxy_pass.as_ref().unwrap();
    assert_eq!(pp.uri.as_deref(), Some("/$uri?$args"));

    // unknown variable → config-time rejection (cf. the ngx_http_script compile-time
    // unknown variable EMERG)
    let block = http_block("server { listen 127.0.0.1:80; proxy_pass http://b/$nope; }");
    let err = parse_http(&block).unwrap_err();
    match err {
        ConfigError::ProxyPassInvalid(msg) => {
            assert!(msg.contains("$nope"), "{}", msg);
        }
        other => panic!("{:?}", other),
    }

    // the ${name} brace form is validated too (cf. the nginx conf lexer: { is
    // an in-word special character — the brace form needs quotes, cf. ngx_conf_read_token)
    let block = http_block("server { listen 127.0.0.1:80; proxy_pass \"http://b/${alsono}\"; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::ProxyPassInvalid(_))
    ));

    // the $$ escape is not a variable
    let block = http_block("server { listen 127.0.0.1:80; proxy_pass http://b/$$lit; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.servers[0].proxy_pass.as_ref().unwrap().uri.as_deref(),
        Some("/$$lit")
    );
}

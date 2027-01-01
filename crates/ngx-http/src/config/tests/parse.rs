//! Config parsing tests: listen/location forms and modifiers, registry
//! dispatch (unknown directives, module removal), value parsers, and the
//! core/auxiliary directive surface (timeouts, sizes, sendfile, alias,
//! try_files, error pages, gzip/sub_filter/concat, access log, log
//! format, regex-location errors).

use super::*;
use crate::config::{
    parse_http, parse_http_with, parse_time_value, AccessLogConfig, ConcatOverride, ConfigError,
    ErrorPageConfig, LocationKind, DEFAULT_CLIENT_MAX_BODY_SIZE, DEFAULT_MAX_RANGES,
};

#[test]
fn typical_config() {
    let block = http_block(
        r#"
            server {
                listen       8080;
                server_name  localhost;
                root         html;

                location /api {
                    root /srv/api;
                }

                location / {
                    index index.html;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.servers.len(), 1);
    let s = &cfg.servers[0];
    assert_eq!(
        s.listen,
        ([0, 0, 0, 0], 8080).into(),
        "纯端口 → 0.0.0.0:8080（对照 nginx 缺省地址行为）"
    );
    assert_eq!(s.listen.to_string(), "0.0.0.0:8080");
    assert_eq!(s.server_name, vec!["localhost"]);
    assert_eq!(s.root, PathBuf::from("html"));
    assert_eq!(s.index, vec!["index.html"]);
    assert_eq!(s.locations.len(), 2);
}

#[test]
fn listen_variants() {
    let block = http_block("server { listen 127.0.0.1:9090; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.servers[0].listen.to_string(), "127.0.0.1:9090");

    let block = http_block("server { listen [::1]:80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.servers[0].listen.to_string(), "[::1]:80");
}

#[test]
fn listen_invalid() {
    let block = http_block("server { listen not_an_addr; }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::ListenInvalid(_))
    ));
}

#[test]
fn listen_missing() {
    let block = http_block("server { root html; }");
    assert_eq!(parse_http(&block), Err(ConfigError::ListenMissing));
}

/// Named locations: `location @name` parses as Named (prefix
/// minus '@'); find_location never matches a named location
/// (mirrors ngx_http_named_location being reachable only via
/// internal redirects).
#[test]
fn named_location_parse_and_skip() {
    let block = http_block(
        r#"
            server {
                listen 80;
                location / { }
                location @fallback { root /err; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(s.locations.len(), 2);
    assert_eq!(s.locations[1].kind, LocationKind::Named);
    assert_eq!(s.locations[1].prefix, "fallback");
    // URI matching never returns a named location (prefix / fallback hit)
    let l = cfg.find_location(s, "/zzz").unwrap();
    assert!(!matches!(l.kind, LocationKind::Named));
    assert_eq!(l.prefix, "/");
}

#[test]
fn etag_autoindex_directives() {
    // default off
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert!(!cfg.servers[0].etag);
    assert!(!cfg.servers[0].autoindex);

    // server-level on
    let block = http_block("server { listen 80; etag on; autoindex on; }");
    let cfg = parse_http(&block).unwrap();
    assert!(cfg.servers[0].etag);
    assert!(cfg.servers[0].autoindex);

    // location-level override + inheritance (server: etag on, autoindex off)
    let block = http_block(
        r#"
            server {
                listen 80;
                etag on;
                location /files {
                    autoindex on;
                }
                location /api {
                    etag off;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let files = cfg.find_location(s, "/files/x").unwrap();
    assert!(s.effective_etag(Some(files)), "etag 继承 server");
    assert!(s.effective_autoindex(Some(files)), "autoindex 覆盖 on");
    let api = cfg.find_location(s, "/api/x").unwrap();
    assert!(!s.effective_etag(Some(api)), "etag 覆盖 off");
    assert!(
        !s.effective_autoindex(Some(api)),
        "autoindex 继承 server（off）"
    );

    // illegal flag → error
    let block = http_block("server { listen 80; etag yes; }");
    assert!(parse_http(&block).is_err());
}

/// listen directive argument set (mirrors ngx_listening_t:
/// ssl/reuseport flag extraction; address forms consistent with
/// existing tests).
#[test]
fn listen_reuseport_flag() {
    let block = http_block("server { listen 8080 reuseport; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(s.listen.port(), 8080);
    assert!(!s.ssl);
    assert!(s.reuseport, "reuseport 参数应置位");

    // coexists with ssl
    let block = http_block("server { listen 8443 ssl reuseport; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert!(s.ssl && s.reuseport);

    // no parameter → default
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert!(!cfg.servers[0].reuseport);
}

/// log_format directive (mirrors ngx_http_log_module: name +
/// escape + format strings; duplicate names error; access_log
/// references by name).
#[test]
fn log_format_directive() {
    let block = http_block(
        r#"
            log_format custom '$remote_addr "$request" $status';
            log_format jsonf escape=json '{"ip": "$remote_addr", "st": $status}';
            access_log /tmp/x.log custom;
            server { listen 80; }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.log_formats.len(), 2);
    assert_eq!(cfg.log_formats[0].0, "custom");
    assert_eq!(
        cfg.log_formats[1].1.escape,
        crate::access_log::LogEscape::Json
    );
    let al = cfg.access_log.as_ref().unwrap();
    assert_eq!(al.format, "custom", "access_log 按名引用");

    // duplicate name → error (cf. the duplicate rejection)
    let block = http_block(
        r#"
            log_format dup '$status';
            log_format dup '$remote_addr';
            server { listen 80; }
        "#,
    );
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::LogFormatInvalid(_)), "{:?}", e);

    // unknown variable → error
    let block = http_block("log_format bad '$no_such'; server { listen 80; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::LogFormatInvalid(_)), "{:?}", e);
}

/// max_ranges directive (mirrors ngx_conf_set_num_slot + merge
/// default NGX_MAX_INT32_VALUE): three-level inheritance, 0 =
/// disabled, invalid values error.
#[test]
fn max_ranges_directive() {
    // default NGX_MAX_INT32_VALUE (cf. the 3811-3812 merge default)
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.max_ranges, DEFAULT_MAX_RANGES);
    let s = &cfg.servers[0];
    assert_eq!(cfg.effective_max_ranges(s, None), DEFAULT_MAX_RANGES);

    // http-level override + server-level override + location inheritance
    let block = http_block(
        r#"
            max_ranges 8;
            server {
                listen 80;
                max_ranges 4;
                location /a { }
                location /b { max_ranges 0; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.max_ranges, 8);
    let s = &cfg.servers[0];
    let a = cfg.find_location(s, "/a/x").unwrap();
    let b = cfg.find_location(s, "/b/x").unwrap();
    assert_eq!(
        cfg.effective_max_ranges(s, Some(a)),
        4,
        "location 继承 server"
    );
    assert_eq!(
        cfg.effective_max_ranges(s, Some(b)),
        0,
        "location 覆盖（0 = 禁用）"
    );

    // illegal value → config-time error (cf. the ngx_conf_set_num_slot EMERG)
    let block = http_block("server { listen 80; max_ranges abc; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::MaxRangesInvalid(_)), "{:?}", e);
}

#[test]
fn if_modified_since_directive() {
    use crate::config::ImsMode;

    // default exact (cf. the nginx 1.27.4 NGX_HTTP_IMS_EXACT default)
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block);
    let cfg = cfg.unwrap();
    assert_eq!(cfg.if_modified_since, ImsMode::Exact);
    assert_eq!(cfg.effective_ims(&cfg.servers[0], None), ImsMode::Exact);

    // http(main)-level override
    let block = http_block("if_modified_since off; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.if_modified_since, ImsMode::Off);

    // server-level override + location inheritance
    let block = http_block(
        r#"
            server {
                listen 80;
                if_modified_since before;
                location /a { }
                location /b { if_modified_since exact; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let a = cfg.find_location(s, "/a/x").unwrap();
    let b = cfg.find_location(s, "/b/x").unwrap();
    assert_eq!(
        cfg.effective_ims(s, Some(a)),
        ImsMode::Before,
        "location 继承 server"
    );
    assert_eq!(
        cfg.effective_ims(s, Some(b)),
        ImsMode::Exact,
        "location 覆盖"
    );

    // illegal value → config-time error (cf. the ngx_conf_set_enum_slot)
    let block = http_block("server { listen 80; if_modified_since substring; }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::ImsModeInvalid(_)), "{:?}", e);
}

#[test]
fn location_level_core_directives() {
    // location-level root/index/client_max_body_size/keepalive_timeout
    // (inheritance semantics: None = inherit from the parent)
    let block = http_block(
        r#"
            server {
                listen 80;
                root /srv/base;
                client_max_body_size 2m;
                keepalive_timeout 30s;
                location /alt {
                    root /srv/alt;
                    index alt.html other.html;
                    client_max_body_size 10k;
                    keepalive_timeout 5s;
                }
                location /plain { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];

    let alt = cfg.find_location(s, "/alt/x").unwrap();
    assert_eq!(alt.root, Some(PathBuf::from("/srv/alt")));
    assert_eq!(s.effective_root(Some(alt)), Path::new("/srv/alt"));
    assert_eq!(
        alt.index,
        Some(vec!["alt.html".to_string(), "other.html".to_string()])
    );
    assert_eq!(s.effective_index(Some(alt)), vec!["alt.html", "other.html"]);
    assert_eq!(alt.client_max_body_size, Some(10 * 1024));
    assert_eq!(
        s.effective_client_max_body_size(Some(alt), 1024 * 1024),
        10 * 1024,
        "location 覆盖 http/server"
    );
    assert_eq!(
        cfg.effective_keepalive_timeout(s, Some(alt)),
        Duration::from_secs(5)
    );

    // not configured → full inheritance (server root / http-level 1m / server-level 30s)
    let plain = cfg.find_location(s, "/plain/x").unwrap();
    assert_eq!(s.effective_root(Some(plain)), Path::new("/srv/base"));
    assert_eq!(s.effective_index(Some(plain)), vec!["index.html"]);
    assert_eq!(
        s.effective_client_max_body_size(Some(plain), 1024),
        2 * 1024 * 1024
    );
    assert_eq!(
        cfg.effective_keepalive_timeout(s, Some(plain)),
        Duration::from_secs(30)
    );
}

#[test]
fn client_max_body_size_directive() {
    // default 1m (cf. the nginx compile-time default)
    let block = http_block("server { listen 80; }");
    assert_eq!(
        parse_http(&block).unwrap().client_max_body_size,
        DEFAULT_CLIENT_MAX_BODY_SIZE
    );

    // byte size + k/m suffix (cf. ngx_parse_size)
    let block = http_block("client_max_body_size 10; server { listen 80; }");
    assert_eq!(parse_http(&block).unwrap().client_max_body_size, 10);
    let block = http_block("client_max_body_size 2k; server { listen 80; }");
    assert_eq!(parse_http(&block).unwrap().client_max_body_size, 2048);
    let block = http_block("client_max_body_size 1m; server { listen 80; }");
    assert_eq!(parse_http(&block).unwrap().client_max_body_size, 1_048_576);

    // server/location inheritance
    let block = http_block(
        r#"
            server {
                listen 80;
                client_max_body_size 100;
                location /up { client_max_body_size 5m; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(
        s.effective_client_max_body_size(None, cfg.client_max_body_size),
        100
    );
    let up = cfg.find_location(s, "/up/x").unwrap();
    assert_eq!(
        s.effective_client_max_body_size(Some(up), cfg.client_max_body_size),
        5 * 1024 * 1024
    );

    // illegal value
    assert!(parse_http(&http_block(
        "client_max_body_size abc; server { listen 80; }"
    ))
    .is_err());
}

#[test]
fn gzip_directives() {
    // default: off + types default text/html + min_length 20 + level 1
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert!(!cfg.gzip.enabled);
    assert_eq!(cfg.gzip.types, vec!["text/html"]);
    assert_eq!(cfg.gzip.min_length, 20);
    assert_eq!(cfg.gzip.comp_level, 1);
    assert!(!cfg.gzip.vary, "gzip_vary 缺省 off（对照 nginx）");

    // http-level all directives
    let block = http_block(
        r#"
            gzip on;
            gzip_types text/plain text/css;
            gzip_min_length 100;
            gzip_comp_level 5;
            gzip_vary on;
            server { listen 80; }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    assert!(cfg.gzip.enabled);
    // cf. the types_slot default text/html pre-seed (seed ∪ list)
    assert_eq!(cfg.gzip.types, vec!["text/html", "text/plain", "text/css"]);
    assert_eq!(cfg.gzip.min_length, 100);
    assert_eq!(cfg.gzip.comp_level, 5);
    assert!(cfg.gzip.vary);

    // three-level merge: http base → server override → location override
    let block = http_block(
        r#"
            gzip on;
            server {
                listen 80;
                gzip_min_length 50;
                location /t {
                    gzip_types text/html;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let g = cfg.effective_gzip(s, None);
    assert!(g.enabled, "http 级 on");
    assert_eq!(g.min_length, 50, "server 级覆盖");
    assert_eq!(g.types, vec!["text/html"], "http 级缺省 types");
    let loc = cfg.find_location(s, "/t/x").unwrap();
    let g2 = cfg.effective_gzip(s, Some(loc));
    assert_eq!(g2.types, vec!["text/html"], "location 级覆盖");
    assert_eq!(g2.min_length, 50, "min_length 继承 server");

    // the `*` sentinel (cf. types_slot (void *)-1): matches any type;
    // duplicate items skipped (cf. the WARN + goto next)
    let block = http_block("server { listen 80; gzip_types text/plain text/PLAIN text/css; }");
    let cfg = parse_http(&block).unwrap();
    let g = cfg.effective_gzip(&cfg.servers[0], None);
    assert_eq!(g.types, vec!["text/html", "text/plain", "text/css"]);
    let block = http_block("server { listen 80; gzip_types *; }");
    let cfg = parse_http(&block).unwrap();
    let g = cfg.effective_gzip(&cfg.servers[0], None);
    assert_eq!(g.types, vec!["*"]);

    // illegal comp_level (>9)
    assert!(parse_http(&http_block("gzip_comp_level 10; server { listen 80; }")).is_err());
}

#[test]
fn sub_filter_directives() {
    // default: no subs + types default text/html + once default on
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let sf = cfg.effective_sub_filter(s, None);
    assert!(sf.subs.is_empty());
    assert_eq!(sf.types, vec!["text/html"]);
    assert!(sf.once);

    // http-level all directives (subs appended in declaration order)
    let block = http_block(
        r#"
            sub_filter foo bar;
            sub_filter baz qux;
            sub_filter_types text/plain text/css;
            sub_filter_once off;
            server { listen 80; }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let sf = cfg.effective_sub_filter(s, None);
    assert_eq!(
        sf.subs,
        vec![
            ("foo".to_string(), "bar".to_string()),
            ("baz".to_string(), "qux".to_string()),
        ]
    );
    assert_eq!(sf.types, vec!["text/plain", "text/css"]);
    assert!(!sf.once);

    // three-level merge: server-level subs wholesale override the http level; once inherits the http level
    let block = http_block(
        r#"
            sub_filter foo bar;
            sub_filter_once off;
            server {
                listen 80;
                sub_filter hello world;
                location /t {
                    sub_filter_once on;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let sf = cfg.effective_sub_filter(s, None);
    assert_eq!(sf.subs, vec![("hello".to_string(), "world".to_string())]);
    assert!(!sf.once, "once 继承 http 级");
    let loc = cfg.find_location(s, "/t/x").unwrap();
    let sf2 = cfg.effective_sub_filter(s, Some(loc));
    assert!(sf2.once, "location 级覆盖 once");

    // illegal forms: args != 2 / types without args / once non-boolean
    assert!(parse_http(&http_block("sub_filter foo; server { listen 80; }")).is_err());
    assert!(parse_http(&http_block("sub_filter_types; server { listen 80; }")).is_err());
    assert!(parse_http(&http_block("sub_filter_once yes2; server { listen 80; }")).is_err());
}

#[test]
fn concat_directives() {
    // default: all off + unique on + delimiter empty (effective parsing)
    let ov = ConcatOverride::default();
    let eff = ov.effective();
    assert!(!eff.enabled);
    assert!(eff.files.is_empty());
    assert!(eff.unique, "concat_unique 缺省 on");
    assert_eq!(eff.delimiter, "");

    // location-level all directives
    let block = http_block(
        r#"
            server {
                listen 80;
                location /c {
                    concat on;
                    concat_files /a.css /b.css /a.css;
                    concat_delimiter ====;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let loc = cfg.find_location(&cfg.servers[0], "/c/x").unwrap();
    let eff = loc.concat.effective();
    assert!(eff.enabled);
    assert_eq!(eff.files, vec!["/a.css", "/b.css", "/a.css"]);
    assert_eq!(eff.delimiter, "====");
    assert!(eff.unique);

    // concat_unique off → no dedup
    let block = http_block(
        r#"
            server {
                listen 80;
                location /c {
                    concat on;
                    concat_files /a.css /a.css;
                    concat_unique off;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let loc = cfg.find_location(&cfg.servers[0], "/c/x").unwrap();
    assert_eq!(loc.concat.effective().files.len(), 2);

    // illegal forms: on/off non-boolean / concat_files without args
    assert!(parse_http(&http_block(
        "server { listen 80; location /c { concat maybe; } }"
    ))
    .is_err());
    assert!(parse_http(&http_block(
        "server { listen 80; location /c { concat_files; } }"
    ))
    .is_err());

    // not accepted in http/server context (location only — deviation recorded)
    assert!(parse_http(&http_block("concat on; server { listen 80; }")).is_err());
}

#[test]
fn try_files_directive() {
    // common forms: $uri $uri/ /index.html
    let block = http_block(
        r#"
            server {
                listen 80;
                location / {
                    try_files $uri $uri/ /index.html;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
    assert_eq!(
        loc.try_files,
        Some(vec![
            "$uri".to_string(),
            "$uri/".to_string(),
            "/index.html".to_string()
        ])
    );

    // =CODE form
    let block = http_block("server { listen 80; location / { try_files $uri =404; } }");
    let cfg = parse_http(&block).unwrap();
    let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
    assert_eq!(
        loc.try_files.clone().unwrap(),
        vec!["$uri".to_string(), "=404".to_string()]
    );

    // illegal forms (unknown variable / no args)
    assert!(parse_http(&http_block(
        "server { listen 80; location / { try_files $other; } }"
    ))
    .is_err());
    assert!(parse_http(&http_block(
        "server { listen 80; location / { try_files; } }"
    ))
    .is_err());
}

#[test]
fn alias_directive() {
    // location-level alias
    let block = http_block(
        r#"
            server {
                listen 80;
                location /images/ {
                    alias /data/pic/;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let loc = cfg.find_location(s, "/images/a.png").unwrap();
    assert_eq!(loc.alias, Some(PathBuf::from("/data/pic/")));

    // no alias → None (root path)
    let block = http_block("server { listen 80; location / { root /srv; } }");
    let cfg = parse_http(&block).unwrap();
    let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
    assert_eq!(loc.alias, None);
}

#[test]
fn error_page_directive() {
    // basic form: codes + target
    let block = http_block("error_page 404 /404.html; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.error_pages,
        vec![ErrorPageConfig {
            codes: vec![404],
            overwrite: None,
            target: "/404.html".into(),
        }]
    );

    // multiple codes + =CODE override
    let block = http_block("error_page 500 502 503 =503 /err.html; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    let ep = &cfg.error_pages[0];
    assert_eq!(ep.codes, vec![500, 502, 503]);
    assert_eq!(ep.overwrite, Some(503));

    // bare = → 200
    let block = http_block("error_page 404 = /ok.html; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.error_pages[0].overwrite, Some(200));

    // server level + location-level inheritance
    let block = http_block(
        r#"
            server {
                listen 80;
                error_page 404 /srv404.html;
                location /api {
                    error_page 404 /api404.html;
                }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    let api = cfg.find_location(s, "/api/x").unwrap();
    let pages = cfg.effective_error_pages(s, Some(api));
    assert_eq!(pages[0].target, "/api404.html", "location 级覆盖");
    let pages = cfg.effective_error_pages(s, None);
    assert_eq!(pages[0].target, "/srv404.html", "server 级");

    // http-level inheritance (server not configured)
    let block = http_block(
        r#"
            error_page 404 /http404.html;
            server { listen 80; }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(
        cfg.effective_error_pages(s, None)[0].target,
        "/http404.html"
    );

    // illegal form
    assert!(parse_http(&http_block("error_page /404.html; server { listen 80; }")).is_err());
    assert!(parse_http(&http_block("error_page 404; server { listen 80; }")).is_err());
    assert!(parse_http(&http_block("error_page 404 =xyz /x; server { listen 80; }")).is_err());
}

#[test]
fn access_log_directive() {
    // default (no directive) → None (simplification: enabled only by explicit configuration)
    let block = http_block("server { listen 80; }");
    assert_eq!(parse_http(&block).unwrap().access_log, None);

    // off → None
    let block = http_block("access_log off; server { listen 80; }");
    assert_eq!(parse_http(&block).unwrap().access_log, None);

    // path → combined default format
    let block = http_block("access_log logs/access.log; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.access_log,
        Some(AccessLogConfig {
            path: PathBuf::from("logs/access.log"),
            format: "combined".to_string(),
        })
    );

    // explicit combined
    let block = http_block("access_log /var/log/nginx/access.log combined; server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.access_log.unwrap().path,
        PathBuf::from("/var/log/nginx/access.log")
    );

    // no args → error
    let block = http_block("access_log; server { listen 80; }");
    assert_eq!(parse_http(&block), Err(ConfigError::AccessLogNoPath));
}

/// Unknown directive → config-time error (mirrors nginx EMERG
/// "unknown directive" — after registry dispatch, directive
/// ownership is the whitelist)
#[test]
fn unknown_directive_error() {
    let block = http_block(
        r#"
            gzip on;
            server {
                listen 80;
                some_future_directive x;
            }
        "#,
    );
    let err = parse_http(&block).unwrap_err();
    assert!(matches!(err, ConfigError::UnknownDirective(_)), "{:?}", err);
    assert!(err.to_string().contains("unknown directive"));
    assert!(err.to_string().contains("some_future_directive"));
}

/// Module add/remove semantics (a direct consequence of
/// registry dispatch):
/// - removing the proxy module → proxy_pass/upstream become
///   unknown directives
/// - removing the gzip module → the gzip directive family is
///   unknown
/// - default registry → all directives available (core
///   directives such as keepalive_timeout)
#[test]
fn module_removal_makes_directives_unknown() {
    use crate::modules::ModuleRegistry;

    let full = "server { listen 80; location /api { proxy_pass http://b:9000; } } gzip on;";
    assert!(parse_http(&http_block(full)).is_ok());

    // registry without the proxy module
    let no_proxy: Vec<std::sync::Arc<dyn crate::modules::HttpModule>> =
        crate::modules::default_modules()
            .into_iter()
            .filter(|m| m.name() != "proxy")
            .collect();
    let reg = ModuleRegistry::new(no_proxy);
    let err = parse_http_with(&http_block(full), &reg).unwrap_err();
    assert!(
        matches!(err, ConfigError::UnknownDirective(_)) && err.to_string().contains("proxy_pass"),
        "{:?}",
        err
    );

    // no gzip module
    let no_gzip: Vec<_> = crate::modules::default_modules()
        .into_iter()
        .filter(|m| m.name() != "gzip")
        .collect();
    let reg2 = ModuleRegistry::new(no_gzip);
    let block2 = http_block("gzip on;\nserver { listen 80; }");
    let err2 = parse_http_with(&block2, &reg2).unwrap_err();
    assert!(
        matches!(err2, ConfigError::UnknownDirective(_)) && err2.to_string().contains("gzip"),
        "{:?}",
        err2
    );
}

/// keepalive_timeout: the registered directive passes syntax
/// validation, the value is not enforced (deferred); invalid
/// time values still error (mirrors ngx_conf_set_msec_slot)
#[test]
fn keepalive_timeout_registered() {
    let block = http_block("keepalive_timeout 65;\nserver { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.keepalive_timeout, Some(Duration::from_secs(65)));
    let bad = http_block("keepalive_timeout abc;\nserver { listen 80; }");
    assert!(parse_http(&bad).is_err());
}

/// client_header_timeout registered directive: http-level parse +
/// invalid-value rejection (cf. the keepalive_timeout registration
/// precedent).
#[test]
fn client_header_timeout_registered() {
    let block = http_block("client_header_timeout 10;\nserver { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.client_header_timeout, Some(Duration::from_secs(10)));
    let bad = http_block("client_header_timeout abc;\nserver { listen 80; }");
    assert!(parse_http(&bad).is_err());
}

#[test]
fn time_value_parsing() {
    assert_eq!(
        parse_time_value("60s", "x").unwrap(),
        Duration::from_secs(60)
    );
    assert_eq!(
        parse_time_value("30", "x").unwrap(),
        Duration::from_secs(30)
    );
    assert_eq!(
        parse_time_value("5m", "x").unwrap(),
        Duration::from_secs(300)
    );
    assert_eq!(
        parse_time_value("2h", "x").unwrap(),
        Duration::from_secs(7200)
    );
    assert_eq!(
        parse_time_value("250ms", "x").unwrap(),
        Duration::from_millis(250)
    );
    assert!(parse_time_value("abc", "x").is_err());
}

#[test]
fn listen_ssl_and_cert_directives() {
    let block = http_block(
        r#"
            server {
                listen 443 ssl;
                ssl_certificate certs/server.pem;
                ssl_certificate_key certs/server.key;
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert!(s.ssl);
    assert_eq!(s.ssl_certificate, Some(PathBuf::from("certs/server.pem")));
    assert_eq!(
        s.ssl_certificate_key,
        Some(PathBuf::from("certs/server.key"))
    );
    assert_eq!(s.listen.port(), 443);
    // no ssl parameter → false
    let block = http_block("server { listen 8080; }");
    let cfg = parse_http(&block).unwrap();
    assert!(!cfg.servers[0].ssl);
}

/// location modifier syntax parsing (mirrors
/// `location [=|~|~*|^~] pattern`)
#[test]
fn location_modifier_kinds() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                location = /exact { }
                location ^~ /pre/ { }
                location ~ \.php$ { }
                location ~* PNG$ { }
                location /plain/ { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(s.locations.len(), 5);
    assert_eq!(s.locations[0].kind, LocationKind::Exact);
    assert_eq!(s.locations[0].prefix, "/exact");
    assert!(s.locations[0].regex.is_none());
    assert_eq!(s.locations[1].kind, LocationKind::PreferPrefix);
    assert_eq!(s.locations[1].prefix, "/pre/");
    assert_eq!(s.locations[2].kind, LocationKind::Regex);
    assert_eq!(s.locations[2].prefix, r"\.php$");
    assert!(s.locations[2].regex.is_some());
    assert_eq!(s.locations[3].kind, LocationKind::RegexCaseInsensitive);
    assert_eq!(s.locations[3].prefix, "PNG$");
    assert_eq!(s.locations[4].kind, LocationKind::Prefix);
    assert_eq!(s.locations[4].prefix, "/plain/");
}

/// Glued modifiers (mirrors ngx_http_core_location's
/// single-argument branch: `=/x`, `^~/x`, `~x`, `~*x`) and
/// two-argument forms with invalid modifiers EMERG
#[test]
fn location_joined_modifiers_and_invalid() {
    let block = http_block(
        r#"
            server {
                listen 8080;
                location =/exact { }
                location ^~/priv/ { }
                location ~\.php$ { }
                location ~*PNG$ { }
                location /plain/ { }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert_eq!(s.locations[0].kind, LocationKind::Exact);
    assert_eq!(s.locations[0].prefix, "/exact");
    assert_eq!(s.locations[1].kind, LocationKind::PreferPrefix);
    assert_eq!(s.locations[1].prefix, "/priv/");
    assert_eq!(s.locations[2].kind, LocationKind::Regex);
    assert_eq!(s.locations[2].prefix, r"\.php$");
    assert!(s.locations[2].regex.is_some());
    assert_eq!(s.locations[3].kind, LocationKind::RegexCaseInsensitive);
    assert_eq!(s.locations[3].prefix, "PNG$");
    assert_eq!(s.locations[4].kind, LocationKind::Prefix);
    assert_eq!(s.locations[4].prefix, "/plain/");

    // two-arg form illegal modifier → EMERG (cf. "invalid location modifier":
    // the `location /foo bar` mod-branch rejection)
    let block = http_block("server { listen 8080; location /foo bar { } }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::LocationInvalid(_)));
    assert!(e.to_string().contains("invalid location modifier"));
}

/// Regex-location config-time validation (mirrors nginx EMERG
/// semantics): invalid regex / proxy_pass URI part rejected;
/// alias capture variables supported
#[test]
fn location_regex_errors() {
    // illegal regex ("*" is not a valid pattern)
    let block = http_block("server { listen 8080; location ~ * { } }");
    assert!(matches!(
        parse_http(&block),
        Err(ConfigError::LocationInvalid(_))
    ));
    // regex + proxy_pass URI part (cf. ngx_http_proxy_module 4427-4446)
    let block =
        http_block("server { listen 8080; location ~ /x$ { proxy_pass http://127.0.0.1:9/; } }");
    let e = parse_http(&block).unwrap_err();
    assert!(matches!(e, ConfigError::LocationInvalid(_)));
    assert!(e.to_string().contains("cannot have URI part"));
    // regex + alias: capture variable expansion implemented ($1..$9) — parsing is legal
    let block = http_block("server { listen 8080; location ~ ^/x/(\\d+)$ { alias /tmp/$1.dat; } }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(
        cfg.servers[0].locations[0].alias.as_deref(),
        Some(std::path::Path::new("/tmp/$1.dat"))
    );
    // single-arg degenerate form: `location = { }` → the nginx else-branch semantics (empty
    // exact pattern) — replicated as-is (cf. the data[0]=='=' stripping)
    let block = http_block("server { listen 8080; location = { } }");
    let cfg = parse_http(&block).unwrap();
    assert_eq!(cfg.servers[0].locations[0].kind, LocationKind::Exact);
    assert_eq!(cfg.servers[0].locations[0].prefix, "");
}

#[test]
fn sendfile_directive() {
    // default off (cf. the nginx sendfile default semantics)
    let block = http_block("server { listen 80; }");
    let cfg = parse_http(&block).unwrap();
    assert!(!cfg.effective_sendfile(&cfg.servers[0], None));
    // http-level on + server-level override + location level (three-level resolution)
    let block = http_block(
        r#"
            sendfile on;
            server {
                listen 80;
                location /a { sendfile off; }
            }
        "#,
    );
    let cfg = parse_http(&block).unwrap();
    let s = &cfg.servers[0];
    assert!(cfg.effective_sendfile(s, None), "http 级 on");
    let loc = cfg.find_location(s, "/a/x").unwrap();
    assert!(
        !cfg.effective_sendfile(s, Some(loc)),
        "location 级 off 覆盖"
    );
    // illegal value rejected (cf. the ngx_conf_set_flag_slot)
    let bad = http_block("sendfile yes_please;\nserver { listen 80; }");
    assert!(parse_http(&bad).is_err());
}

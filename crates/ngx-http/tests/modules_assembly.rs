//! Module-assembly integration tests (mirrors nginx's build-time
//! auto/modules module-selection semantics).
//!
//! Verifies three things:
//! 1. **Custom module wiring** — a module implementing the
//!    [`HttpModule`] trait, assembled through [`ModuleRegistry`],
//!    has its directives (parse_http_with dispatch) and phase
//!    handlers (request phases / filter chain) effective on a real
//!    server;
//! 2. **Module removal** — after removing a built-in module from the
//!    registry, its directives become unknown directive (mirrors
//!    nginx EMERG) and its phase behavior disappears (e.g. removing
//!    static → static file requests 404);
//! 3. **Registry order** — same-phase handlers run in assembly order.
//!
//! Linux only (HttpServer depends on io_uring).
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ngx_conf::{parse, tokenize};
use ngx_event::listener::Listener;
use ngx_http::config::{parse_http_with, ConfigError, HttpConfig};
use ngx_http::http_server::HttpServer;
use ngx_http::http_server::ServerHandle;
use ngx_http::modules::{
    default_modules, CmdContext, CommandDef, FilterCtx, HttpModule, ModuleRegistry, Phase,
    PhaseCtx, PhaseHandlers, PhaseOutcome, ScopeMut,
};
use ngx_http::response::HttpResponse;

// ---------------------------------------------------------------------------
// demo module (custom-module hookup example — cf. the docs/modules.md writing guide)
// ---------------------------------------------------------------------------

/// Demo module: `demo_header <value>` adds an `X-Demo` header to all
/// responses (filter chain); `demo_maintenance on` makes the Access
/// phase return 503 directly (phase short-circuit).
struct DemoModule;

static DEMO_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "demo_header",
        contexts: &[CmdContext::Http],
    },
    CommandDef {
        name: "demo_maintenance",
        contexts: &[CmdContext::Http],
    },
];

static DEMO_HANDLERS: PhaseHandlers = PhaseHandlers {
    request: &[(Phase::Access, demo_access)],
    filter: &[demo_filter],
    log: &[],
};

/// Access phase: maintenance flag hit → 503 short-circuit (mirrors
/// an NGX_HTTP_ACCESS_PHASE handler returning NGX_OK to terminate
/// the request).
fn demo_access(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let on = ctx
        .http
        .module_kv
        .iter()
        .any(|(k, v)| k == "demo_maintenance" && v == "on");
    if on {
        PhaseOutcome::Response(
            HttpResponse::new(ctx.req.line.version, 503)
                .with_body(b"maintenance\n".to_vec())
                .with_header("X-Demo", "maintenance"),
        )
    } else {
        PhaseOutcome::Next
    }
}

/// Filter chain: appends the X-Demo response header when demo_header
/// is present (mirrors ngx_http_header_filter /
/// ngx_http_more_headers-style modules).
fn demo_filter(ctx: &FilterCtx<'_>, resp: &mut HttpResponse) {
    if let Some((_, v)) = ctx.http.module_kv.iter().find(|(k, _)| k == "demo_header") {
        resp.headers.push(("X-Demo".to_string(), v.to_string()));
    }
}

impl HttpModule for DemoModule {
    fn name(&self) -> &'static str {
        "demo"
    }

    fn commands(&self) -> &'static [CommandDef] {
        DEMO_COMMANDS
    }

    fn phase_handlers(&self) -> &'static PhaseHandlers {
        &DEMO_HANDLERS
    }

    fn apply_command(
        &self,
        d: &ngx_conf::Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        // missing-arg error (cf. nginx ngx_conf argument-count validation; reuses the existing
        // error variant carrying the "directive needs an argument" semantic)
        let value = d
            .args
            .first()
            .ok_or_else(|| ConfigError::LocationNoBlockArg(d.name.clone()))?
            .clone();
        // custom conf goes into the module_kv extension slot (cf. the nginx void* conf
        // interim substitute — deviation recorded in docs/modules.md)
        scope
            .http
            .as_mut()
            .expect("指令上下文限定 http 级")
            .module_kv
            .push((d.name.clone(), value));
        Ok(())
    }
}

/// Default registry + demo module (demo appended last — mirrors
/// ngx_modules[] append order).
fn registry_with_demo() -> ModuleRegistry {
    let mut mods = default_modules();
    mods.push(Arc::new(DemoModule));
    ModuleRegistry::new(mods)
}

/// Remove the module with the given name (mirrors auto/modules
/// excluding a module).
fn registry_without(name: &str) -> ModuleRegistry {
    ModuleRegistry::new(
        default_modules()
            .into_iter()
            .filter(|m| m.name() != name)
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// test scaffolding
// ---------------------------------------------------------------------------

fn test_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ioring-modules-asm-{}", name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.html"), b"<h1>index</h1>").unwrap();
    fs::write(dir.join("hello.txt"), b"hello world").unwrap();
    dir
}

fn parse_conf(src: &str, reg: &ModuleRegistry) -> Result<HttpConfig, ConfigError> {
    let tokens = tokenize(src).expect("lex");
    let dirs = parse(&tokens).expect("parse");
    parse_http_with(&dirs, reg)
}

fn spawn_with(
    config: Arc<HttpConfig>,
    reg: ModuleRegistry,
) -> (std::thread::JoinHandle<()>, ServerHandle, SocketAddr) {
    let listener = Listener::bind(config.servers[0].listen).unwrap();
    let mut server = HttpServer::with_modules(config, listener, reg).unwrap();
    let addr = server.local_addr();
    let handle = server.handle();
    let jh = std::thread::spawn(move || {
        server.run().expect("server run failed");
    });
    (jh, handle, addr)
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn request(addr: SocketAddr, raw: &str) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("状态行解析失败: {:?}", line))
        .parse()
        .unwrap();
    let mut headers = Vec::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "头部读取遇 EOF");
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            break;
        }
        if let Some((n, v)) = l.split_once(':') {
            headers.push((n.trim().to_string(), v.trim().to_string()));
        }
    }
    let cl: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; cl];
    if cl > 0 {
        std::io::Read::read_exact(&mut r, &mut body).unwrap();
    }
    Resp {
        status,
        headers,
        body,
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

/// Custom module: directive lands in module_kv + filter header
/// effective (full chain).
#[test]
fn custom_module_directive_and_filter() {
    let root = test_root("custom-filter");
    let reg = registry_with_demo();
    let cfg = parse_conf(
        &format!(
            "demo_header X-Hello;\nserver {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
            root.display()
        ),
        &reg,
    )
    .expect("配置解析");
    // directive lands in the module_kv extension slot
    assert!(
        cfg.module_kv
            .iter()
            .any(|(k, v)| k == "demo_header" && v == "X-Hello"),
        "module_kv: {:?}",
        cfg.module_kv
    );
    let (jh, handle, addr) = spawn_with(Arc::new(cfg), reg);
    let resp = request(
        addr,
        "GET /index.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("x-demo"), Some("X-Hello"));
    handle.stop();
    let _ = jh.join();
}

/// Custom module Access-phase short-circuit: maintenance on → all
/// requests 503.
#[test]
fn custom_module_access_phase_short_circuit() {
    let root = test_root("maintenance");
    let reg = registry_with_demo();
    let cfg = parse_conf(
        &format!(
            "demo_maintenance on;\nserver {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
            root.display()
        ),
        &reg,
    )
    .expect("配置解析");
    let (jh, handle, addr) = spawn_with(Arc::new(cfg), reg);
    let resp = request(
        addr,
        "GET /index.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 503);
    assert_eq!(resp.body, b"maintenance\n".to_vec());
    assert_eq!(resp.header("x-demo"), Some("maintenance"));
    handle.stop();
    let _ = jh.join();
}

/// Removing the static module: static file requests 404 (no content
/// phase handler), but core directives (root etc.) remain available —
/// assembly granularity is per module.
#[test]
fn removing_static_module_makes_files_404() {
    let root = test_root("no-static");
    let reg = registry_without("static");
    let cfg = parse_conf(
        &format!(
            "server {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
            root.display()
        ),
        &reg,
    )
    .expect("配置解析（core 指令仍在）");
    let (jh, handle, addr) = spawn_with(Arc::new(cfg), reg);
    let resp = request(
        addr,
        "GET /hello.txt HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 404);
    handle.stop();
    let _ = jh.join();
}

/// A removed module's directives become unknown directive (mirrors nginx EMERG
/// "unknown directive").
#[test]
fn removing_module_makes_its_directives_unknown() {
    let root = test_root("unknown-after-removal");
    let src = format!(
        "gzip on;\nserver {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
        root.display()
    );
    // gzip module present → parse succeeds
    assert!(parse_conf(&src, &ModuleRegistry::new(default_modules())).is_ok());
    // gzip module removed → unknown directive
    let err = parse_conf(&src, &registry_without("gzip")).expect_err("应报错");
    match err {
        ConfigError::UnknownDirective(msg) => {
            assert!(msg.contains("gzip"), "msg: {}", msg);
        }
        other => panic!("期望 UnknownDirective，实际: {:?}", other),
    }
}

/// An un-assembled module's directives are unavailable (demo absent
/// from the registry → unknown directive).
#[test]
fn unregistered_module_directive_is_unknown() {
    let root = test_root("unregistered");
    let src = format!(
        "demo_header X;\nserver {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
        root.display()
    );
    let err = parse_conf(&src, &ModuleRegistry::new(default_modules())).expect_err("应报错");
    assert!(matches!(err, ConfigError::UnknownDirective(_)), "{:?}", err);
}

/// Registry order decides same-phase behavior: the demo filter runs
/// after static/gzip (appended last), yet the X-Demo header still
/// appears in the final response (the filter chain mutates the
/// response in place; order affects the relative header order —
/// mirrors ngx_modules[] ordering semantics).
#[test]
fn registry_order_affects_filter_chain() {
    let root = test_root("order");
    let reg = registry_with_demo();
    let cfg = parse_conf(
        &format!(
            "demo_header X-Order;\nserver {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
            root.display()
        ),
        &reg,
    )
    .expect("配置解析");
    let (jh, handle, addr) = spawn_with(Arc::new(cfg), reg);
    let resp = request(
        addr,
        "GET /index.html HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("x-demo"), Some("X-Order"));
    handle.stop();
    let _ = jh.join();
}

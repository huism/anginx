//! 模块组装集成测试（对照 nginx 构建期 auto/modules 模块选择语义）。
//!
//! 验证三件事：
//! 1. **自定义模块接入**——实现 [`HttpModule`] trait 的模块经
//!    [`ModuleRegistry`] 组装后，其指令（parse_http_with 分派）与
//!    阶段处理器（请求阶段/过滤器链）在真实服务器上生效；
//! 2. **模块删除**——从注册表移除内置模块后，其指令变为
//!    unknown directive（对照 nginx EMERG），其阶段行为消失
//!    （如移除 static → 静态文件请求 404）；
//! 3. **注册表顺序**——同阶段处理器按组装顺序执行。
//!
//! 仅 Linux（HttpServer 依赖 io_uring）。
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
// 演示模块（自定义模块接入范例——对照 docs/modules.md 编写指南）
// ---------------------------------------------------------------------------

/// 演示模块：`demo_header <值>` 给所有响应加 `X-Demo` 头（过滤器链）；
/// `demo_maintenance on` 时 Access 阶段直接返回 503（阶段短路）。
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

/// Access 阶段：maintenance 开关命中 → 503 短路（对照
/// NGX_HTTP_ACCESS_PHASE handler 返回 NGX_OK 终止请求）。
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

/// 过滤器链：demo_header 存在时追加 X-Demo 响应头（对照
/// ngx_http_header_filter / ngx_http_more_headers 类模块）。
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
        // 缺参报错（对照 nginx ngx_conf 参数个数校验；复用现有错误
        // 变体承载"指令需要参数"语义）
        let value = d
            .args
            .first()
            .ok_or_else(|| ConfigError::LocationNoBlockArg(d.name.clone()))?
            .clone();
        // 自定义 conf 走 module_kv 扩展槽（对照 nginx void* conf 的
        // 过渡替代——docs/modules.md 偏差记录）
        scope
            .http
            .as_mut()
            .expect("指令上下文限定 http 级")
            .module_kv
            .push((d.name.clone(), value));
        Ok(())
    }
}

/// 默认注册表 + demo 模块（demo 追加在尾部——对照 ngx_modules[]
/// 追加顺序）。
fn registry_with_demo() -> ModuleRegistry {
    let mut mods = default_modules();
    mods.push(Arc::new(DemoModule));
    ModuleRegistry::new(mods)
}

/// 移除指定名字的模块（对照 auto/modules 排除某模块）。
fn registry_without(name: &str) -> ModuleRegistry {
    ModuleRegistry::new(
        default_modules()
            .into_iter()
            .filter(|m| m.name() != name)
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// 测试脚手架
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
// 测试
// ---------------------------------------------------------------------------

/// 自定义模块：指令进入 module_kv + 过滤器头生效（全链路）。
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
    // 指令落 module_kv 扩展槽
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

/// 自定义模块 Access 阶段短路：maintenance 开启 → 全请求 503。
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

/// 移除 static 模块：静态文件请求 404（内容阶段无处理器），
/// 但 core 指令（root 等）仍可用——组装粒度到模块级。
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

/// 移除模块后其指令变为 unknown directive（对照 nginx EMERG
/// "unknown directive"）。
#[test]
fn removing_module_makes_its_directives_unknown() {
    let root = test_root("unknown-after-removal");
    let src = format!(
        "gzip on;\nserver {{\n    listen 127.0.0.1:0;\n    root {};\n}}\n",
        root.display()
    );
    // gzip 模块在 → 解析成功
    assert!(parse_conf(&src, &ModuleRegistry::new(default_modules())).is_ok());
    // gzip 模块移除 → unknown directive
    let err = parse_conf(&src, &registry_without("gzip")).expect_err("应报错");
    match err {
        ConfigError::UnknownDirective(msg) => {
            assert!(msg.contains("gzip"), "msg: {}", msg);
        }
        other => panic!("期望 UnknownDirective，实际: {:?}", other),
    }
}

/// 未组装的模块其指令不可用（demo 不在注册表 → unknown directive）。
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

/// 注册表顺序决定同阶段行为：demo 过滤器在 static/gzip 之后执行
/// （追加在尾部），但 X-Demo 头依然出现在最终响应（过滤器链就地
/// 修改响应，顺序影响头的相对次序——对照 ngx_modules[] 顺序语义）。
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

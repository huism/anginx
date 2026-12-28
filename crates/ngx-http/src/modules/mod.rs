//! 模块设施：模块注册表 + 指令注册表 + 阶段引擎。
//!
//! nginx 的核心竞争力是**模块插件化**——功能以模块组织、可自由组装
//! 与增删。本设施复刻该体系（对照关系）：
//!
//! | nginx | 本项目 |
//! |---|---|
//! | `ngx_module_t`（src/core/ngx_module.h） | [`HttpModule`] trait |
//! | `ngx_http_module_t`（src/http/ngx_http_module.h，create/merge conf 回调） | [`HttpModule`]（conf 合并语义由模块 free function 承载，见 docs/modules.md 偏差记录） |
//! | `ngx_command_t` 注册表（name + conf 上下文 + set 函数） | [`CommandDef`]（name + contexts）+ [`HttpModule::apply_command`] |
//! | 阶段引擎 `NGX_HTTP_*_PHASE`（src/http/ngx_http_request.c） | [`Phase`] + [`PhaseHandlers`]（Request/Filter/Log 三类） |
//! | `ngx_modules[]`（auto/modules 构建期生成） | [`ModuleRegistry`] + [`default_modules`]（显式组装） |
//! | `void*` conf 槽 + conf_offset | 类型化 conf 字段（Rust 类型系统等价；[`HttpConfig::module_kv`] 为自定义模块提供扩展槽——偏差记录于 docs/modules.md） |
//!
//! **组装与增删语义**：注册表组成决定可用指令与阶段行为——
//! - 移除模块 → 其指令成为未知指令（配置期报错，对照 nginx EMERG
//!   "unknown directive"）+ 其阶段处理器消失（对照编译期
//!   `--without-http_proxy_module`）
//! - 新增模块 → 实现 [`HttpModule`] 并加入注册表（见 docs/modules.md
//!   编写指南）
//! - CONTENT 阶段处理器按注册表顺序执行（对照 ngx_modules[] 顺序决定
//!   同阶段 handler 顺序）：proxy 在 static 之前——proxy 未配置时
//!   Declined，static 兜底

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ngx_conf::Directive;

use crate::config::{
    AccessLogConfig, CompiledRegex, ConcatOverride, ConfigError, ErrorPageConfig, GzipOverride,
    HttpConfig, LocationConfig, LocationKind, ProxyPassConfig, ProxyTimeoutOverride, ProxyTimeouts,
    ServerConfig, SubFilterOverride, UpstreamConfig,
};
use crate::parse::ParsedRequest;
use crate::response::HttpResponse;

// ---------------------------------------------------------------------------
// 指令注册表条目（对照 ngx_command_t 子集：name + 上下文）
// ---------------------------------------------------------------------------

/// 指令生效上下文（对照 NGX_HTTP_MAIN_CONF / NGX_HTTP_SRV_CONF /
/// NGX_HTTP_LOC_CONF）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdContext {
    /// http 块（NGX_HTTP_MAIN_CONF）
    Http,
    /// server 块（NGX_HTTP_SRV_CONF）
    Server,
    /// location 块（NGX_HTTP_LOC_CONF）
    Location,
}

/// 指令定义（对照 `ngx_command_t` 的 name + type 上下位子集；set
/// 函数由 [`HttpModule::apply_command`] 承载）。
#[derive(Debug, Clone, Copy)]
pub struct CommandDef {
    /// 指令名
    pub name: &'static str,
    /// 生效上下文（可多级）
    pub contexts: &'static [CmdContext],
}

// ---------------------------------------------------------------------------
// 阶段引擎（对照 ngx_http_core_phase_engine 的阶段子集）
// ---------------------------------------------------------------------------

/// 请求处理阶段（对照 `NGX_HTTP_*_PHASE` 中本项目有实义者；
/// POST_READ/SERVER_REWRITE/FIND_CONFIG/REWRITE/PRECONTENT/POST_ACCESS
/// 未实现——偏差记录于 docs/modules.md）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// NGX_HTTP_PREACCESS_PHASE（try_files 对照 ngx_http_try_files_module）
    PreAccess,
    /// NGX_HTTP_ACCESS_PHASE（访问控制——当前无内置模块，自定义模块扩展点）
    Access,
    /// NGX_HTTP_CONTENT_PHASE（proxy/static 对照 ngx_http_proxy_module /
    /// ngx_http_static_module；注册表顺序决定同阶段优先级）
    Content,
}

/// 代理计划（proxy 模块 → http_server 的数据面交接：模块决定"代理到
/// 哪"，传输层（io_uring 状态机）执行——对照 ngx_http_proxy_module
/// 的决策与 ngx_http_upstream 的执行分层）。
#[derive(Debug, Clone)]
pub struct ProxyPlan {
    /// proxy_pass 解析结果
    pub pass: ProxyPassConfig,
    /// 上游 URI（location 前缀替换后）
    pub upstream_uri: Vec<u8>,
    /// 合并后的超时三元组
    pub timeouts: ProxyTimeouts,
}

/// 阶段处理器输出（对照 `ngx_http_phase_handler_t` 返回值的
/// NGX_DECLINED/NGX_OK/NGX_ERROR/NGX_DONE 语义子集）。
#[derive(Debug)]
pub enum PhaseOutcome {
    /// NGX_DECLINED：交由后续处理器/阶段
    Next,
    /// NGX_OK：终止性响应（try_files 命中/fallback 等）
    Response(HttpResponse),
    /// 异步上游转发（proxy 模块产出；http_server 执行管线）
    Proxy(ProxyPlan),
}

/// 请求阶段处理器上下文（一次请求周期内不可变视图）。
pub struct PhaseCtx<'a> {
    /// 已解析请求
    pub req: &'a ParsedRequest,
    /// 归一化后 URI 路径
    pub normalized: &'a [u8],
    /// http 级配置
    pub http: &'a crate::config::HttpConfig,
    /// 匹配到的 server
    pub server: &'a ServerConfig,
    /// 匹配到的 location（无则为 None——主 location 语义）
    pub loc: Option<&'a LocationConfig>,
    /// keepalive 意图
    pub keep_alive: bool,
    /// 有效 root（core 继承解析后）
    pub root: PathBuf,
    /// 有效 index
    pub index: Vec<String>,
    /// 有效 etag
    pub etag: bool,
    /// 有效 autoindex
    pub autoindex: bool,
}

/// 请求阶段处理器（PreAccess/Access/Content）。
pub type RequestHandler = fn(&PhaseCtx<'_>) -> PhaseOutcome;

/// 响应过滤器上下文（对照 ngx_http_output_filter 链可见的请求级信息：
/// gzip 等变换需 method/accept-encoding/层级 conf）。
pub struct FilterCtx<'a> {
    /// 已解析请求
    pub req: &'a ParsedRequest,
    /// http 级配置
    pub http: &'a HttpConfig,
    /// 匹配到的 server
    pub server: &'a ServerConfig,
    /// 匹配到的 location
    pub loc: Option<&'a LocationConfig>,
}

/// 响应过滤器（对照 ngx_http_output_filter 链——gzip 等响应变换；
/// 按注册表顺序链式执行，就地修改响应）。
pub type FilterHandler = fn(&FilterCtx<'_>, &mut HttpResponse);

/// LOG 阶段处理器上下文（对照 NGX_HTTP_LOG_PHASE：响应定稿后记录）。
pub struct LogCtx<'a> {
    /// 已解析请求
    pub req: &'a ParsedRequest,
    /// 定稿响应
    pub resp: &'a HttpResponse,
    /// 客户端地址
    pub remote_addr: &'a str,
    /// 当前 Unix 秒
    pub now_secs: u64,
    /// http 级配置（模块自取 conf）
    pub http: &'a crate::config::HttpConfig,
}

/// LOG 阶段处理器：Some(日志行) / None（不记录——模块未配置）。
pub type LogHandler = fn(&LogCtx<'_>) -> Option<String>;

/// 模块的阶段处理器表（对照 `ngx_phase_t phases[]` + 过滤器/日志链）。
pub struct PhaseHandlers {
    /// 请求阶段处理器（同阶段内按注册表顺序）
    pub request: &'static [(Phase, RequestHandler)],
    /// 响应过滤器链
    pub filter: &'static [FilterHandler],
    /// LOG 阶段处理器（首个 Some 生效）
    pub log: &'static [LogHandler],
}

/// 空处理器表（常量）。
pub const NO_HANDLERS: PhaseHandlers = PhaseHandlers {
    request: &[],
    filter: &[],
    log: &[],
};

// ---------------------------------------------------------------------------
// 配置作用域（apply_command 的写入目标）
// ---------------------------------------------------------------------------

/// http 级作用域（parse_http 累积器的可变视图）。
pub struct HttpScope<'a> {
    pub servers: &'a mut Vec<ServerConfig>,
    pub access_log: &'a mut Option<AccessLogConfig>,
    pub error_pages: &'a mut Vec<ErrorPageConfig>,
    pub client_max_body_size: &'a mut u64,
    pub gzip_over: &'a mut GzipOverride,
    pub upstreams: &'a mut Vec<UpstreamConfig>,
    /// 自定义模块扩展槽（键值对；nginx `void*` conf 的过渡替代——
    /// docs/modules.md 偏差记录）
    pub module_kv: &'a mut Vec<(String, String)>,
    /// keepalive_timeout（http 级累积）
    pub keepalive_timeout: &'a mut Option<std::time::Duration>,
    /// sub_filter 覆盖（http 级累积——对照 ngx_http_sub_filter_module）
    pub sub_filter_over: &'a mut SubFilterOverride,
}

/// server 级作用域（parse_server 累积器的可变视图）。
pub struct ServerScope<'a> {
    pub listen: &'a mut Option<(std::net::SocketAddr, bool)>,
    pub ssl_certificate: &'a mut Option<PathBuf>,
    pub ssl_certificate_key: &'a mut Option<PathBuf>,
    pub server_name: &'a mut Vec<String>,
    pub root: &'a mut Option<PathBuf>,
    pub index: &'a mut Option<Vec<String>>,
    pub etag: &'a mut bool,
    pub autoindex: &'a mut bool,
    pub error_pages: &'a mut Option<Vec<ErrorPageConfig>>,
    pub client_max_body_size: &'a mut Option<u64>,
    pub gzip_over: &'a mut GzipOverride,
    pub proxy_pass: &'a mut Option<ProxyPassConfig>,
    pub proxy_timeout: &'a mut ProxyTimeoutOverride,
    pub locations: &'a mut Vec<LocationConfig>,
    /// keepalive_timeout（server 级覆盖）
    pub keepalive_timeout: &'a mut Option<std::time::Duration>,
    /// sub_filter 覆盖（server 级）
    pub sub_filter_over: &'a mut SubFilterOverride,
}

/// location 级作用域（结构字段由 location 解析器预置；指令写入
/// 块内累积器）。
pub struct LocationScope<'a> {
    /// 匹配类型（结构预置）
    pub kind: LocationKind,
    /// pattern 文本（结构预置）
    pub prefix: String,
    /// 编译后正则（结构预置）
    pub regex: Option<CompiledRegex>,
    pub root: &'a mut Option<PathBuf>,
    pub index: &'a mut Option<Vec<String>>,
    pub etag: &'a mut Option<bool>,
    pub autoindex: &'a mut Option<bool>,
    pub error_pages: &'a mut Option<Vec<ErrorPageConfig>>,
    pub client_max_body_size: &'a mut Option<u64>,
    pub alias: &'a mut Option<PathBuf>,
    pub try_files: &'a mut Option<Vec<String>>,
    pub gzip_over: &'a mut GzipOverride,
    pub proxy_pass: &'a mut Option<ProxyPassConfig>,
    pub proxy_timeout: &'a mut ProxyTimeoutOverride,
    /// keepalive_timeout（location 级覆盖）
    pub keepalive_timeout: &'a mut Option<std::time::Duration>,
    /// sub_filter 覆盖（location 级）
    pub sub_filter_over: &'a mut SubFilterOverride,
    /// concat 指令组（location 级——对照 ngx_http_concat_module）
    pub concat_over: &'a mut ConcatOverride,
}

/// 指令作用域句柄（apply_command 参数：按上下文恰有一级为 Some）。
pub struct ScopeMut<'a> {
    /// http 级（CmdContext::Http）
    pub http: Option<HttpScope<'a>>,
    /// server 级（CmdContext::Server）
    pub server: Option<ServerScope<'a>>,
    /// location 级（CmdContext::Location）
    pub location: Option<LocationScope<'a>>,
}

impl<'a> ScopeMut<'a> {
    /// http 级句柄
    pub fn http(s: HttpScope<'a>) -> Self {
        ScopeMut {
            http: Some(s),
            server: None,
            location: None,
        }
    }
    /// server 级句柄
    pub fn server(s: ServerScope<'a>) -> Self {
        ScopeMut {
            http: None,
            server: Some(s),
            location: None,
        }
    }
    /// location 级句柄
    pub fn location(s: LocationScope<'a>) -> Self {
        ScopeMut {
            http: None,
            server: None,
            location: Some(s),
        }
    }
}

// ---------------------------------------------------------------------------
// 模块 trait（对照 ngx_module_t + ngx_http_module_t）
// ---------------------------------------------------------------------------

/// HTTP 模块（对照 `ngx_module_t`（type = NGX_HTTP_MODULE）与
/// `ngx_http_module_t` 的合并：nginx 将指令表/阶段表/conf 回调分散
/// 于两个结构，本项目收敛为一个 trait——偏差记录于 docs/modules.md）。
pub trait HttpModule: Send + Sync {
    /// 模块名（对照 ngx_module_t.name，如 "http_proxy_module"）
    fn name(&self) -> &'static str;

    /// 拥有的指令表（对照 `ngx_command_t commands[]`；空 = 无指令）
    fn commands(&self) -> &'static [CommandDef] {
        &[]
    }

    /// 阶段处理器表（对照 `ngx_phase_t phases[]` + 过滤器/日志链）
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        &NO_HANDLERS
    }

    /// 指令应用（对照 ngx_command_t 的 set 函数）。模块只应收到
    /// `commands()` 声明过的指令；scope 层级由指令上下文决定；
    /// `reg` 供嵌套块指令（server/location）递归解析。
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        reg: &ModuleRegistry,
    ) -> Result<(), ConfigError>;

    /// 本模块对该 location 是否接受任意方法（对照 handler 分派期
    /// 方法判定：proxy 接受任意方法；static 仅 GET/HEAD——否则
    /// core 层 405）。注册表聚合查询见
    /// [`ModuleRegistry::accepts_any_method_for`]。
    fn accepts_any_method_for(
        &self,
        _server: &ServerConfig,
        _loc: Option<&LocationConfig>,
    ) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// 模块注册表（对照 ngx_modules[]）
// ---------------------------------------------------------------------------

/// 模块注册表：组装顺序即同阶段处理器执行顺序（对照 ngx_modules[]
/// 由 auto/modules 生成顺序决定阶段 handler 次序）。Clone：h2
/// proxy 流任务的 LOG 阶段依赖（模块 Arc 共享）。
#[derive(Default, Clone)]
pub struct ModuleRegistry {
    modules: Vec<Arc<dyn HttpModule>>,
}

impl ModuleRegistry {
    /// 以给定模块列表建注册表（顺序保留）。
    pub fn new(modules: Vec<Arc<dyn HttpModule>>) -> Self {
        ModuleRegistry { modules }
    }

    /// 模块列表（只读）。
    pub fn modules(&self) -> &[Arc<dyn HttpModule>] {
        &self.modules
    }

    /// 指令查找（对照 ngx_conf_file 按 ngx_command_t 注册表分派）：
    /// 名 + 上下文命中返回属主模块。
    pub fn find_command(&self, name: &str, ctx: CmdContext) -> Option<&dyn HttpModule> {
        self.modules.iter().find_map(|m| {
            m.commands()
                .iter()
                .any(|c| c.name == name && c.contexts.contains(&ctx))
                .then_some(m.as_ref())
        })
    }

    /// 某请求阶段的处理器（注册表顺序）。
    pub fn request_handlers(&self, phase: Phase) -> Vec<&dyn HttpModule> {
        self.modules
            .iter()
            .filter(|m| m.phase_handlers().request.iter().any(|(p, _)| *p == phase))
            .map(|m| m.as_ref())
            .collect()
    }

    /// 响应过滤器链（注册表顺序）。
    pub fn filter_chain(&self) -> Vec<FilterHandler> {
        self.modules
            .iter()
            .flat_map(|m| m.phase_handlers().filter.iter().copied())
            .collect()
    }

    /// LOG 阶段处理器（注册表顺序；首个 Some 生效）。
    pub fn log_handlers(&self) -> Vec<LogHandler> {
        self.modules
            .iter()
            .flat_map(|m| m.phase_handlers().log.iter().copied())
            .collect()
    }

    /// 是否存在接受任意方法的模块（对照 handler 分派期的方法判定
    /// 聚合——proxy 注册且该 location 配置了 proxy_pass 时为 true）。
    pub fn accepts_any_method_for(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> bool {
        self.modules
            .iter()
            .any(|m| m.accepts_any_method_for(server, loc))
    }

    /// 按名取模块（测试/自定义组装用）。
    pub fn get(&self, name: &str) -> Option<&dyn HttpModule> {
        self.modules
            .iter()
            .find(|m| m.name() == name)
            .map(|m| m.as_ref())
    }

    /// 执行请求阶段（注册表顺序；首个非 Next 结果即胜——对照阶段
    /// 引擎 handler 链语义 NGX_DECLINED → 下一处理器）。
    pub fn run_phase(&self, phase: Phase, ctx: &PhaseCtx<'_>) -> PhaseOutcome {
        for m in &self.modules {
            for (p, h) in m.phase_handlers().request {
                if *p == phase {
                    let out = h(ctx);
                    if !matches!(out, PhaseOutcome::Next) {
                        return out;
                    }
                }
            }
        }
        PhaseOutcome::Next
    }

    /// 响应过滤器链（注册表顺序，就地修改——对照
    /// ngx_http_output_filter 链）。
    pub fn run_filters(&self, ctx: &FilterCtx<'_>, resp: &mut HttpResponse) {
        for m in &self.modules {
            for f in m.phase_handlers().filter {
                f(ctx, resp);
            }
        }
    }

    /// LOG 阶段（注册表顺序；首个 Some 生效——对照
    /// NGX_HTTP_LOG_PHASE handler 链）。
    pub fn run_log(&self, ctx: &LogCtx<'_>) -> Option<String> {
        for m in &self.modules {
            for h in m.phase_handlers().log {
                if let Some(line) = h(ctx) {
                    return Some(line);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// 请求解析辅助（模块处理器复用；从 http_server 迁移语义）
// ---------------------------------------------------------------------------

/// 由已解析请求构造 StaticRequest 所需字段集（static/try_files 模块
/// 共用——对照 ngx_http_static_module 的 r->... 取用）。
pub fn static_request_of<'a>(
    ctx: &PhaseCtx<'a>,
    version: crate::parse::HttpVersion,
) -> crate::static_mod::StaticRequest<'a> {
    crate::static_mod::StaticRequest {
        method: ctx.req.line.method,
        version,
        keep_alive: ctx.keep_alive,
        etag_enabled: ctx.etag,
        autoindex: ctx.autoindex,
        args: ctx.req.line.args.as_deref(),
        range: ctx.req.header("range"),
        if_modified_since: ctx.req.header("if-modified-since"),
        if_none_match: ctx.req.header("if-none-match"),
        if_match: ctx.req.header("if-match"),
        if_unmodified_since: ctx.req.header("if-unmodified-since"),
    }
}

/// URI 路径映射（root/alias 双路径——对照 ngx_http_map_uri_to_path）。
pub fn map_uri_path(loc: Option<&LocationConfig>, root: &Path, uri: &[u8]) -> Option<PathBuf> {
    if let Some(l) = loc {
        if let Some(alias) = &l.alias {
            // 正则 location：$1..$9 捕获展开（对照 static handler 同源）
            return Some(
                if matches!(
                    l.kind,
                    LocationKind::Regex | LocationKind::RegexCaseInsensitive
                ) {
                    crate::static_mod::expand_alias_captures(alias, l.regex.as_ref(), uri)
                } else {
                    crate::static_mod::map_alias_path(alias, uri, l.prefix.len())
                },
            );
        }
    }
    crate::static_mod::map_uri_to_path(root, uri)
}

pub use builtin::*;

#[path = "builtin.rs"]
mod builtin;

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 默认注册表：模块齐备、顺序契约（proxy 先于 static——CONTENT
    /// 阶段兜底语义）、指令归属正确。
    #[test]
    fn default_registry_contract() {
        let reg = ModuleRegistry::new(default_modules());
        let names: Vec<&str> = reg.modules().iter().map(|m| m.name()).collect();
        // 对照 nginx 模块集（本项目内置七模块）
        assert!(names.contains(&"core"), "{:?}", names);
        assert!(names.contains(&"static"), "{:?}", names);
        assert!(names.contains(&"proxy"), "{:?}", names);
        assert!(names.contains(&"gzip"), "{:?}", names);
        assert!(names.contains(&"try_files"), "{:?}", names);
        assert!(names.contains(&"access_log"), "{:?}", names);
        assert!(names.contains(&"ssl"), "{:?}", names);
        // CONTENT 顺序：proxy 在 static 前（static 兜底）
        let pi = names.iter().position(|n| *n == "proxy").unwrap();
        let si = names.iter().position(|n| *n == "static").unwrap();
        assert!(
            pi < si,
            "proxy 须先于 static（对照 ngx_modules[] 顺序契约）"
        );
    }

    #[test]
    fn command_lookup_by_context() {
        let reg = ModuleRegistry::new(default_modules());
        // proxy_pass：server + location 级
        assert!(reg.find_command("proxy_pass", CmdContext::Server).is_some());
        assert!(reg
            .find_command("proxy_pass", CmdContext::Location)
            .is_some());
        assert!(reg.find_command("proxy_pass", CmdContext::Http).is_none());
        // try_files：仅 location
        assert!(reg
            .find_command("try_files", CmdContext::Location)
            .is_some());
        assert!(reg.find_command("try_files", CmdContext::Server).is_none());
        // access_log：仅 http
        assert!(reg.find_command("access_log", CmdContext::Http).is_some());
        assert!(reg.find_command("access_log", CmdContext::Server).is_none());
        // gzip 指令组：三级
        for ctx in [CmdContext::Http, CmdContext::Server, CmdContext::Location] {
            assert!(reg.find_command("gzip_types", ctx).is_some(), "{:?}", ctx);
        }
        // sub_filter 指令组：三级
        for cmd in ["sub_filter", "sub_filter_types", "sub_filter_once"] {
            for ctx in [CmdContext::Http, CmdContext::Server, CmdContext::Location] {
                assert!(reg.find_command(cmd, ctx).is_some(), "{:?} {:?}", cmd, ctx);
            }
        }
        // 未知指令
        assert!(reg
            .find_command("no_such_directive", CmdContext::Http)
            .is_none());
    }

    #[test]
    fn phase_handler_ordering() {
        let reg = ModuleRegistry::new(default_modules());
        // PREACCESS：try_files
        let pre = reg.request_handlers(Phase::PreAccess);
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0].name(), "try_files");
        // CONTENT：proxy + concat + static（注册表顺序——concat 命中
        // 即合并交付，static 兜底）
        let content = reg.request_handlers(Phase::Content);
        let cnames: Vec<&str> = content.iter().map(|m| m.name()).collect();
        assert_eq!(cnames, vec!["proxy", "concat", "static"]);
        // concat 指令组：仅 location
        for cmd in [
            "concat",
            "concat_files",
            "concat_unique",
            "concat_delimiter",
        ] {
            assert!(
                reg.find_command(cmd, CmdContext::Location).is_some(),
                "{cmd}"
            );
            assert!(reg.find_command(cmd, CmdContext::Http).is_none(), "{cmd}");
            assert!(reg.find_command(cmd, CmdContext::Server).is_none(), "{cmd}");
        }
        // 过滤器：sub_filter → gzip（注册序：替换作用于未压缩体）
        assert_eq!(reg.filter_chain().len(), 2);
        assert_eq!(
            reg.modules
                .iter()
                .filter(|m| !m.phase_handlers().filter.is_empty())
                .map(|m| m.name())
                .collect::<Vec<_>>(),
            vec!["sub_filter", "gzip"]
        );
        // LOG：access_log
        assert_eq!(reg.log_handlers().len(), 1);
    }

    /// 增删语义：无 proxy 模块的注册表 → proxy_pass 未知指令 +
    /// CONTENT 阶段只剩 concat + static + 方法接受聚合变化。
    #[test]
    fn registry_without_proxy_module() {
        let modules: Vec<Arc<dyn HttpModule>> = default_modules()
            .into_iter()
            .filter(|m| m.name() != "proxy")
            .collect();
        let reg = ModuleRegistry::new(modules);
        assert!(reg
            .find_command("proxy_pass", CmdContext::Location)
            .is_none());
        assert!(reg.find_command("upstream", CmdContext::Http).is_none());
        let content = reg.request_handlers(Phase::Content);
        let cnames: Vec<&str> = content.iter().map(|m| m.name()).collect();
        assert_eq!(
            cnames,
            vec!["concat", "static"],
            "proxy 移除后 CONTENT 剩 concat + static"
        );
        // 方法接受聚合：无 proxy → false（405 判定恢复 GET/HEAD only）
        assert!(!reg.accepts_any_method_for(&test_server(None), None));
    }

    fn test_server(proxy_pass: Option<ProxyPassConfig>) -> ServerConfig {
        ServerConfig {
            sub_filter: Default::default(),
            listen: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            server_name: Vec::new(),
            root: PathBuf::from("html"),
            index: vec!["index.html".to_string()],
            locations: Vec::new(),
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: GzipOverride::default(),
            proxy_pass,
            proxy_timeout: ProxyTimeoutOverride::default(),
            ssl: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
        }
    }

    #[test]
    fn accepts_any_method_tracks_proxy_conf() {
        let reg = ModuleRegistry::new(default_modules());
        // 无 proxy_pass → false（static 仅 GET/HEAD → 405 路径）
        assert!(!reg.accepts_any_method_for(&test_server(None), None));
        // server 级 proxy_pass → true
        let srv = test_server(Some(ProxyPassConfig {
            host: "127.0.0.1".into(),
            port: 8080,
            uri: None,
        }));
        assert!(reg.accepts_any_method_for(&srv, None));
    }
}

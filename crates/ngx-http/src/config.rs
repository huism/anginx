//! HTTP 配置解析：Directive 树 → 语义配置。
//!
//! 对照 nginx `src/http/ngx_http_core_module.c` 的 http/server/location/
//! listen/root/index 指令处理。
//!
//! # M3 简化决策（记录于 docs/PROGRESS.md）
//!
//! - `listen`：支持 `port` 与 `host:port`（unix socket / 默认端口继承等
//!   对照 ngx_listen 的完整语义留后续里程碑）
//! - `location`：仅前缀匹配（最长优先，对照 find_static_location 语义核心）；
//!   精确/通配/正则与 radix tree 留 M4+
//! - `server_name`：精确匹配优先，否则第一个 server 为默认（nginx 的
//!   通配/正则/完整优先级树留后续）
//! - 未知指令：**配置期报错**（对照 nginx EMERG "unknown directive"；
//!   指令经模块注册表分派——模块增删后其指令即未知，见 modules/）
//!
//! # 模块注册表分派（对照 ngx_conf_file + ngx_command_t 注册表）
//!
//! http/server/location 三层的指令循环均经 [`ModuleRegistry::find_command`]
//! 分派到属主模块的 `apply_command`；结构块（server/location）由 core
//! 模块递归解析。自定义注册表入口：[`parse_http_with`]。

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ngx_conf::Directive;

use crate::modules::{
    default_registry, CmdContext, HttpScope, LocationScope, ModuleRegistry, ScopeMut, ServerScope,
};

/// 对照 nginx 编译期默认（prefix/html、index.html、default_type）。
pub const DEFAULT_ROOT: &str = "html";
pub const DEFAULT_INDEX: &str = "index.html";
/// 对照 nginx `client_max_body_size` 缺省 1m。
pub const DEFAULT_CLIENT_MAX_BODY_SIZE: u64 = 1024 * 1024;

/// keepalive_timeout 缺省（对照 nginx NGX_HTTP_KEEPALIVE_TIMEOUT =
/// 75s；空闲 keepalive 连接超时关闭）
pub const DEFAULT_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    pub servers: Vec<ServerConfig>,
    /// access log（对照 ngx_http_log_module；M4：仅 http 级指令，
    /// None = 关闭）。nginx 默认开启（logs/access.log combined）——
    /// M4 简化为显式配置才开启，默认行为对齐留后续。
    pub access_log: Option<AccessLogConfig>,
    /// http 级 error_page（对照 ngx_http_core_module error_page；
    /// server/location 未配置时继承至此级）
    pub error_pages: Vec<ErrorPageConfig>,
    /// http 级 client_max_body_size（对照 ngx_http_core_module，
    /// 缺省 1m；server/location 未配置时继承至此值）
    pub client_max_body_size: u64,
    /// http 级 gzip 配置（对照 ngx_http_gzip_module 缺省值；
    /// server/location 级以 GzipOverride 部分覆盖）
    pub gzip: crate::gzip::GzipConfig,
    /// upstream 组列表（对照 ngx_http_upstream_module；proxy_pass
    /// host 命中组名时轮询选择目标）
    pub upstreams: Vec<UpstreamConfig>,
    /// 自定义模块扩展槽（键值对；http 级。对照 nginx `void*` conf 槽
    /// 的过渡替代——内置模块用类型化字段，自定义模块经此传递配置；
    /// 偏差记录于 docs/modules.md）
    pub module_kv: Vec<(String, String)>,
    /// http 级 keepalive_timeout（对照 ngx_http_core_module；None =
    /// 未配置 → 缺省 75s 空闲强制——对照 nginx 缺省值）
    pub keepalive_timeout: Option<Duration>,
    /// http 级 sub_filter 覆盖（对照 ngx_http_sub_filter_module）
    pub sub_filter: SubFilterOverride,
}

/// sub_filter 指令组的层级部分覆盖（None = 继承上级；对照
/// ngx_http_sub_filter_module 的 subs/types/once 三要素与
/// ngx_conf_merge 合并语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubFilterOverride {
    /// `sub_filter string replacement;`（声明序追加——对照 subs
    /// 数组；覆盖语义：本级有声明则整体替换继承值）
    pub subs: Option<Vec<(String, String)>>,
    /// `sub_filter_types mime-type...`（None = 缺省 text/html——
    /// 对照 sub_filter_types 指令；`*` = 全类型）
    pub types: Option<Vec<String>>,
    /// `sub_filter_once on|off`（None = 缺省 on——仅首处替换）
    pub once: Option<bool>,
}

/// sub_filter 生效配置（effective_sub_filter 三级合并产物）。
#[derive(Debug, Clone, PartialEq)]
pub struct SubFilterEffective {
    /// 替换对（声明序）
    pub subs: Vec<(String, String)>,
    /// 类型列表（缺省 ["text/html"]）
    pub types: Vec<String>,
    /// 仅首处替换（对照 sub_filter_once 缺省 on）
    pub once: bool,
}

/// concat 指令组（对照 ngx_http_concat_module；仅 location 级——
/// 偏差：nginx 的 concat_unique/concat_delimiter 允许 http/server
/// 上下文，本项目收敛至 location）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConcatOverride {
    /// `concat on|off`（缺省 off）
    pub enabled: Option<bool>,
    /// `concat_files file...`（root 相对路径列表）
    pub files: Option<Vec<String>>,
    /// `concat_unique on|off`（缺省 on——重复文件仅合并一次）
    pub unique: Option<bool>,
    /// `concat_delimiter string`（缺省空）
    pub delimiter: Option<String>,
}

/// concat 生效配置（effective 解析产物；缺省 unique = true、
/// delimiter 空——对照 ngx_http_concat_module 缺省）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcatEffective {
    pub enabled: bool,
    pub files: Vec<String>,
    pub unique: bool,
    pub delimiter: String,
}

impl ConcatOverride {
    /// 生效值解析（None → 缺省）。
    pub fn effective(&self) -> ConcatEffective {
        ConcatEffective {
            enabled: self.enabled.unwrap_or(false),
            files: self.files.clone().unwrap_or_default(),
            unique: self.unique.unwrap_or(true),
            delimiter: self.delimiter.clone().unwrap_or_default(),
        }
    }
}

/// gzip 指令的层级部分覆盖（None = 继承上级；对照 ngx_conf_merge
/// 的逐指令合并语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GzipOverride {
    /// `gzip on/off`
    pub enabled: Option<bool>,
    /// `gzip_types ...`
    pub types: Option<Vec<String>>,
    /// `gzip_min_length N`
    pub min_length: Option<usize>,
    /// `gzip_comp_level N`
    pub comp_level: Option<u32>,
    /// `gzip_vary on/off`
    pub vary: Option<bool>,
}

impl GzipOverride {
    /// 应用到基础配置（逐级叠加）。
    pub fn apply(&self, base: &mut crate::gzip::GzipConfig) {
        if let Some(v) = self.enabled {
            base.enabled = v;
        }
        if let Some(v) = &self.types {
            base.types = v.clone();
        }
        if let Some(v) = self.min_length {
            base.min_length = v;
        }
        if let Some(v) = self.comp_level {
            base.comp_level = v;
        }
        if let Some(v) = self.vary {
            base.vary = v;
        }
    }
}

/// error_page 指令条目（对照 ngx_http_err_page_t）。
///
/// 语法：`error_page codes... [=CODE] target;`
/// - target `/uri`：内部错误页（M4：仅一层，目标自身出错回退内置页，
///   对照 recursive_error_pages off 缺省）
/// - target `http(s)://...`：外部重定向（对照 send_error_page Location
///   分支：overwrite 为 3xx 时用之，否则 302）
/// - target `@name`：命名 location（M4 不支持，回退内置页）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorPageConfig {
    pub codes: Vec<u16>,
    /// `=` 覆盖状态码（None = 无 `=`，保留原错误码；Some(200) =
    /// `=` 或 `=200`；对照 err_page->overwrite）
    pub overwrite: Option<u16>,
    pub target: String,
}

/// access log 配置（对照 `access_log path [format];` / `off`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessLogConfig {
    pub path: PathBuf,
    pub format: crate::access_log::AccessLogFormat,
}

/// proxy_pass 配置（对照 `ngx_http_proxy_module.c` 的 URL 解析子集；
/// M5.1：仅 `http://` scheme——`https://` 需 TLS，留 M6）。
///
/// 对照要点：
/// - host[:port]（IPv6 `[..]` 支持，对照 ngx_inet_getport/ngx_parse_url
///   子集）；缺省端口 80
/// - URI 部分（首个 `/` 起）：location 前缀替换语义（对照
///   ngx_http_proxy_create_request 中 plcf->location.len 替换 +
///   uri 尾部拼接）；None = 透传原始 uri
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyPassConfig {
    pub host: String,
    pub port: u16,
    pub uri: Option<String>,
}

/// upstream 组内单服务器（对照 `ngx_http_upstream_server_t` 子集）。
/// weight：加权轮询调度权重（http_server `rr_pick`，对照
/// ngx_http_upstream_round_robin_peer_t.weight；须 ≥ 1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamServer {
    pub host: String,
    pub port: u16,
    pub weight: u32,
}

/// upstream 块（对照 `ngx_http_upstream_module.c` 指令组；
/// server 列表 + 加权轮询；无容错摘除/一致性哈希）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamConfig {
    pub name: String,
    pub servers: Vec<UpstreamServer>,
    /// `keepalive connections;`（对照 ngx_http_upstream_keepalive_module
    /// 指令；缺省 0 = 关闭——对照 nginx 须显式配置）
    pub keepalive: usize,
}

/// proxy 超时缺省值（对照 ngx_http_proxy_module 的 proxy_*_timeout
/// 缺省 60s）。
pub const DEFAULT_PROXY_TIMEOUT: Duration = Duration::from_secs(60);

/// 已解析的 proxy 超时三元组（server/location 合并后）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyTimeouts {
    /// proxy_connect_timeout（对照 upstream 连接建立期）
    pub connect: Duration,
    /// proxy_read_timeout（对照相邻两次读之间的上限）
    pub read: Duration,
    /// proxy_send_timeout（对照相邻两次写之间的上限）
    pub send: Duration,
}

impl Default for ProxyTimeouts {
    fn default() -> Self {
        ProxyTimeouts {
            connect: DEFAULT_PROXY_TIMEOUT,
            read: DEFAULT_PROXY_TIMEOUT,
            send: DEFAULT_PROXY_TIMEOUT,
        }
    }
}

/// proxy 超时指令的层级部分覆盖（None = 继承上级；对照
/// ngx_conf_merge 语义——逐指令独立继承）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyTimeoutOverride {
    pub connect: Option<Duration>,
    pub read: Option<Duration>,
    pub send: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub server_name: Vec<String>,
    pub root: PathBuf,
    pub index: Vec<String>,
    pub locations: Vec<LocationConfig>,
    /// `etag` 指令（对照 ngx_http_core_module etag，缺省 off）
    pub etag: bool,
    /// `autoindex` 指令（对照 ngx_http_autoindex_module，缺省 off）
    pub autoindex: bool,
    /// server 级 error_page（None = 继承 http 级；对照 merge 语义）
    pub error_pages: Option<Vec<ErrorPageConfig>>,
    /// server 级 client_max_body_size（None = 继承）
    pub client_max_body_size: Option<u64>,
    /// server 级 gzip 覆盖（对照 ngx_http_gzip_module 指令组）
    pub gzip: GzipOverride,
    /// server 级 proxy_pass（对照 ngx_http_proxy_module NGX_HTTP_SRV_CONF）
    pub proxy_pass: Option<ProxyPassConfig>,
    /// server 级 proxy 超时覆盖（对照 proxy_*_timeout NGX_HTTP_SRV_CONF）
    pub proxy_timeout: ProxyTimeoutOverride,
    /// `listen ... ssl`（对照 ngx_http_ssl_module NGX_HTTP_SRV_CONF）
    pub ssl: bool,
    /// ssl_certificate 路径（PEM；对照 ssl_certificate 指令）
    pub ssl_certificate: Option<PathBuf>,
    /// ssl_certificate_key 路径（PEM；对照 ssl_certificate_key 指令）
    pub ssl_certificate_key: Option<PathBuf>,
    /// server 级 keepalive_timeout（None = 继承 http 级）
    pub keepalive_timeout: Option<Duration>,
    /// server 级 sub_filter 覆盖（对照 ngx_http_sub_filter_module）
    pub sub_filter: SubFilterOverride,
}

/// location 匹配类型（对照 nginx `location [=|~|~*|^~] pattern`
/// 修饰符语法——ngx_http_core_module.c 的 LMT 类型子集；命名
/// location `@name` 不支持）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationKind {
    /// `location /path`——前缀匹配（最长优先）
    Prefix,
    /// `location = /path`——精确匹配（即刻胜出，对照 NGX_OK 分支）
    Exact,
    /// `location ^~ /path`——前缀匹配且跳过正则（对照 noregex）
    PreferPrefix,
    /// `location ~ pattern`——正则（大小写敏感；声明序首个命中胜出）
    Regex,
    /// `location ~* pattern`——正则（大小写不敏感）
    RegexCaseInsensitive,
    /// `location @name`——命名 location（对照 clcf->named：URI 永不
    /// 匹配；仅内部重定向到达——error_page @name / try_files @name，
    /// 对照 ngx_http_named_location：保留原 URI 换 loc_conf）
    Named,
}

/// 编译后正则包装（regex::Regex 本身不 impl PartialEq/Eq——手工
/// 比较 pattern 源 as_str；Clone/Debug 委托）。
#[derive(Clone)]
pub struct CompiledRegex(regex::Regex);

impl CompiledRegex {
    /// Compile a pattern (shared by location parsing and external
    /// consumers, e.g. doc examples).
    ///
    /// ```
    /// use ngx_http::config::CompiledRegex;
    ///
    /// let re = CompiledRegex::new(r"/avatar/(\d+)", false).unwrap();
    /// assert!(re.is_match("/avatar/42"));
    /// ```
    pub fn new(pat: &str, case_insensitive: bool) -> Result<CompiledRegex, ConfigError> {
        compile_regex(pat, case_insensitive)
    }

    pub fn is_match(&self, s: &str) -> bool {
        self.0.is_match(s)
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
    /// 捕获组（$1..$n——对照 r->captures；组 0 不含，索引 N-1 ↔ $N）。
    pub fn captures(&self, s: &str) -> Option<Vec<Option<String>>> {
        let caps = self.0.captures(s)?;
        let mut v = Vec::new();
        for i in 1..caps.len() {
            v.push(caps.get(i).map(|m| m.as_str().to_string()));
        }
        Some(v)
    }
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Regex({:?})", self.0.as_str())
    }
}

impl PartialEq for CompiledRegex {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl Eq for CompiledRegex {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationConfig {
    /// 匹配类型（M9 起支持 =/~/~*/^~ 修饰符；缺省 Prefix）
    pub kind: LocationKind,
    /// pattern 文本（前缀/精确/^~：URI 前缀——alias/proxy 前缀替换
    /// 用 prefix.len()，对照 plcf->location.len；正则：pattern 源
    /// ——正则 location 禁 proxy_pass URI 部分（对照 nginx EMERG），
    /// 故替换分支对正则不可达）
    pub prefix: String,
    /// 编译后正则（仅 Regex/RegexCaseInsensitive；解析期编译，失败
    /// → ConfigError::LocationInvalid）
    pub regex: Option<CompiledRegex>,
    /// 覆盖 server 级 root（None = 继承）
    pub root: Option<PathBuf>,
    /// 覆盖 server 级 index（None = 继承）
    pub index: Option<Vec<String>>,
    /// 覆盖 server 级 etag（None = 继承）
    pub etag: Option<bool>,
    /// 覆盖 server 级 autoindex（None = 继承）
    pub autoindex: Option<bool>,
    /// 覆盖 server 级 error_page（None = 继承；对照 merge：location
    /// 未配置则整体继承上级，不逐项合并）
    pub error_pages: Option<Vec<ErrorPageConfig>>,
    /// 覆盖 server 级 client_max_body_size（None = 继承）
    pub client_max_body_size: Option<u64>,
    /// `alias` 路径（对照 NGX_HTTP_LOC_CONF：仅 location 级；
    /// 语义：uri 去掉 location 前缀长度后拼接此路径——对照
    /// ngx_http_map_uri_to_path 的 uri[alias..] 替换）
    pub alias: Option<PathBuf>,
    /// `try_files` 参数列表（对照 ngx_http_try_files phase，仅
    /// location 级）。M4 支持形式：`$uri`、`$uri/`、`=CODE`、
    /// `/uri`（末位内部重定向 fallback）；其余变量留后续。
    pub try_files: Option<Vec<String>>,
    /// location 级 gzip 覆盖
    pub gzip: GzipOverride,
    /// location 级 proxy_pass（对照 NGX_HTTP_LOC_CONF：覆盖 server 级）
    pub proxy_pass: Option<ProxyPassConfig>,
    /// location 级 proxy 超时覆盖（对照 NGX_HTTP_LOC_CONF）
    pub proxy_timeout: ProxyTimeoutOverride,
    /// location 级 keepalive_timeout（None = 继承上级）
    pub keepalive_timeout: Option<Duration>,
    /// location 级 sub_filter 覆盖（对照 ngx_http_sub_filter_module）
    pub sub_filter: SubFilterOverride,
    /// location 级 concat 指令组（对照 ngx_http_concat_module；仅
    /// location 级——偏差见 ConcatOverride）
    pub concat: ConcatOverride,
}

impl ServerConfig {
    /// 解析 location 继承后的有效 root/index。
    pub fn effective_root(&self, loc: Option<&LocationConfig>) -> PathBuf {
        loc.and_then(|l| l.root.clone())
            .unwrap_or_else(|| self.root.clone())
    }

    pub fn effective_index(&self, loc: Option<&LocationConfig>) -> Vec<String> {
        loc.and_then(|l| l.index.clone())
            .unwrap_or_else(|| self.index.clone())
    }

    /// etag 指令继承（对照 ngx_conf_merge_uint_value 语义）。
    pub fn effective_etag(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.etag).unwrap_or(self.etag)
    }

    /// autoindex 指令继承。
    pub fn effective_autoindex(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.autoindex).unwrap_or(self.autoindex)
    }

    /// proxy 超时继承（对照 ngx_conf_merge 逐指令：location 字段 →
    /// server 字段 → 缺省 60s）。
    pub fn effective_proxy_timeouts(&self, loc: Option<&LocationConfig>) -> ProxyTimeouts {
        let pick =
            |lf: Option<Duration>, sf: Option<Duration>| lf.or(sf).unwrap_or(DEFAULT_PROXY_TIMEOUT);
        let lf = loc.map(|l| &l.proxy_timeout);
        ProxyTimeouts {
            connect: pick(lf.and_then(|o| o.connect), self.proxy_timeout.connect),
            read: pick(lf.and_then(|o| o.read), self.proxy_timeout.read),
            send: pick(lf.and_then(|o| o.send), self.proxy_timeout.send),
        }
    }

    /// proxy_pass 继承（对照 NGX_HTTP_LOC_CONF merge：location 覆盖
    /// server）。
    pub fn effective_proxy_pass<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a ProxyPassConfig> {
        loc.and_then(|l| l.proxy_pass.as_ref())
            .or(self.proxy_pass.as_ref())
    }

    /// client_max_body_size 继承。
    pub fn effective_client_max_body_size(
        &self,
        loc: Option<&LocationConfig>,
        http_default: u64,
    ) -> u64 {
        loc.and_then(|l| l.client_max_body_size)
            .or(self.client_max_body_size)
            .unwrap_or(http_default)
    }
}

impl HttpConfig {
    /// error_page 三级解析（对照 ngx_conf_merge：location 未配置 →
    /// server → http 级整体继承）。
    pub fn effective_error_pages<'a>(
        &'a self,
        server: &'a ServerConfig,
        loc: Option<&'a LocationConfig>,
    ) -> &'a [ErrorPageConfig] {
        loc.and_then(|l| l.error_pages.as_deref())
            .or(server.error_pages.as_deref())
            .unwrap_or(self.error_pages.as_slice())
    }

    /// gzip 三级解析（对照 ngx_conf_merge 逐指令合并：http 基值 →
    /// server 覆盖 → location 覆盖）。
    pub fn effective_gzip(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> crate::gzip::GzipConfig {
        let mut g = self.gzip.clone();
        server.gzip.apply(&mut g);
        if let Some(l) = loc {
            l.gzip.apply(&mut g);
        }
        g
    }

    /// sub_filter 三级解析（对照 ngx_conf_merge：http 基值 →
    /// server 覆盖 → location 覆盖；缺省 types = ["text/html"]、
    /// once = true——对照 ngx_http_sub_filter_module 缺省）。
    pub fn effective_sub_filter(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> SubFilterEffective {
        let mut subs: Vec<(String, String)> = Vec::new();
        let mut types: Vec<String> = Vec::new();
        let mut once: Option<bool> = None;
        for ov in [&self.sub_filter, &server.sub_filter]
            .into_iter()
            .chain(loc.map(|l| &l.sub_filter))
        {
            if let Some(v) = &ov.subs {
                subs = v.clone();
            }
            if let Some(v) = &ov.types {
                types = v.clone();
            }
            if ov.once.is_some() {
                once = ov.once;
            }
        }
        if types.is_empty() {
            types.push("text/html".into());
        }
        SubFilterEffective {
            subs,
            types,
            once: once.unwrap_or(true),
        }
    }

    /// keepalive_timeout 三级解析（对照 ngx_conf_merge：location →
    /// server → http）。None（全级未配置）→ 缺省 **75s**（对照
    /// nginx NGX_HTTP_KEEPALIVE_TIMEOUT 缺省）。
    pub fn effective_keepalive_timeout(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Duration {
        loc.and_then(|l| l.keepalive_timeout)
            .or(server.keepalive_timeout)
            .or(self.keepalive_timeout)
            .unwrap_or(DEFAULT_KEEPALIVE_TIMEOUT)
    }
}

impl HttpConfig {
    /// server 选择（默认 server = servers[0]——单 listener 语义）。
    pub fn find_server(&self, host: Option<&str>) -> &ServerConfig {
        self.find_server_for(host, 0)
    }

    /// server 选择（对照 ngx_http_find_virtual_server + ngx_hash_
    /// find_combined + ngx_http_core_server_name）。优先级：精确
    /// （大小写不敏感）→ 前导通配 `*.suffix`（suffix 本身与子域）→
    /// 尾通配 `prefix.*`（至少一个子域标签）→ 正则 `~pat`（声明序）
    /// → 默认 server（`default_idx`——多 listener 时为该地址首个
    /// 声明 server，对照 nginx per-addr_conf 默认；nginx
    /// default_server 标志未解析，偏差）。
    pub fn find_server_for(&self, host: Option<&str>, default_idx: usize) -> &ServerConfig {
        let default_idx = default_idx.min(self.servers.len() - 1);
        let h = match host {
            Some(h) => h.to_lowercase(),
            None => return &self.servers[default_idx],
        };
        if h.is_empty() {
            return &self.servers[default_idx];
        }
        // 1. 精确匹配（nginx ngx_strlow 大小写不敏感）
        for s in &self.servers {
            if s.server_name.iter().any(|n| n.to_lowercase() == h) {
                return s;
            }
        }
        // 2/3. 通配（nginx ngx_hash_find_combined 序：wc_head 先于
        // wc_tail）。`*.suffix` 匹配 suffix 本身与任意子域；
        // `prefix.*` 要求至少一个尾标签（对照 ngx_hash_find_wc_tail
        // i==len → NULL）
        for head in [true, false] {
            for s in &self.servers {
                for n in &s.server_name {
                    let nl = n.to_lowercase();
                    if head {
                        if let Some(suffix) = nl.strip_prefix("*.") {
                            if h == suffix
                                || h.len() > suffix.len() && h.ends_with(&format!(".{suffix}"))
                            {
                                return s;
                            }
                        }
                    } else if let Some(prefix) = nl.strip_suffix(".*") {
                        if h.len() > prefix.len() && h.starts_with(&format!("{prefix}.")) {
                            return s;
                        }
                    }
                }
            }
        }
        // 4. 正则 server_name（`~pat`；nginx 声明序——本项目按 server
        // 声明序展平近似。大小写：模式含大写 → caseless，对照
        // ngx_http_core_server_name 的 NGX_REGEX_CASELESS 判定）
        for s in &self.servers {
            for n in &s.server_name {
                let Some(pat) = n.strip_prefix('~') else {
                    continue;
                };
                if let Some(re) = server_name_regex(pat) {
                    if re.is_match(&h) {
                        return s;
                    }
                }
            }
        }
        // 5. 默认 server（per-listener：default_idx）
        &self.servers[default_idx]
    }

    /// upstream 组查找（proxy_pass host 命中组名；对照
    /// ngx_http_upstream_get_by_name——M5.2 大小写敏感精确匹配，
    /// nginx 为大小写不敏感）。
    pub fn find_upstream(&self, name: &str) -> Option<usize> {
        self.upstreams.iter().position(|u| u.name == name)
    }

    /// location 选择（对照 ngx_http_core_find_location +
    /// find_static_location 语义）：
    /// 精确（`=`）即刻胜出 > `^~` 最长前缀（跳过正则——对照
    /// noregex）> 声明序首个正则命中 > 最长前缀。未配置任何
    /// location 时返回 None → http 层用 server 默认。
    pub fn find_location<'a>(
        &self,
        server: &'a ServerConfig,
        uri_path: &str,
    ) -> Option<&'a LocationConfig> {
        let mut exact: Option<&LocationConfig> = None;
        let mut best: Option<&LocationConfig> = None;
        for loc in &server.locations {
            match loc.kind {
                LocationKind::Exact => {
                    if uri_path == loc.prefix {
                        exact = Some(loc);
                    }
                }
                LocationKind::Prefix | LocationKind::PreferPrefix => {
                    if uri_path.starts_with(loc.prefix.as_str()) {
                        best = match best {
                            None => Some(loc),
                            Some(b) if loc.prefix.len() > b.prefix.len() => Some(loc),
                            Some(b) => Some(b),
                        };
                    }
                }
                LocationKind::Regex | LocationKind::RegexCaseInsensitive => {
                    // 正则延后评估（前缀/精确先行）
                }
                LocationKind::Named => {
                    // 命名 location 永不参与 URI 匹配（对照
                    // ngx_http_named_location 仅内部重定向到达）
                }
            }
        }
        if exact.is_some() {
            return exact;
        }
        if let Some(b) = best {
            if b.kind == LocationKind::PreferPrefix {
                return Some(b);
            }
        }
        for loc in &server.locations {
            if let Some(re) = loc.regex.as_ref() {
                if re.is_match(uri_path) {
                    return Some(loc);
                }
            }
        }
        best
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    NoServer,
    ServerNoBlock,
    ListenMissing,
    ListenInvalid(String),
    LocationNoPrefix,
    LocationNoBlockArg(String),
    LocationInvalid(String),
    AccessLogNoPath,
    ErrorPageInvalid(String),
    SizeInvalid(String),
    TryFilesInvalid(String),
    ProxyPassInvalid(String),
    AddressInvalid(String),
    UpstreamNoBlock,
    UpstreamInvalid(String),
    TimeInvalid(String),
    /// 未知指令（对照 nginx EMERG "unknown directive \"%V\", in %V"——
    /// 模块增删后其指令即成为未知指令：注册表分派的直接后果）
    UnknownDirective(String),
    /// 非法 server_name（对照 ngx_http_core_server_name EMERG
    /// "server name \"%V\" is invalid"）
    ServerNameInvalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::NoServer => write!(f, "no server directive in http block"),
            ConfigError::ServerNoBlock => write!(f, "server directive requires a block"),
            ConfigError::ListenMissing => write!(f, "server requires a listen directive"),
            ConfigError::ListenInvalid(s) => write!(f, "invalid listen address '{}'", s),
            ConfigError::LocationNoPrefix => write!(f, "location requires a prefix argument"),
            ConfigError::LocationNoBlockArg(s) => {
                write!(f, "invalid directive argument in location: {}", s)
            }
            ConfigError::LocationInvalid(s) => write!(f, "invalid location: {}", s),
            ConfigError::AccessLogNoPath => write!(f, "access_log requires a path argument"),
            ConfigError::ErrorPageInvalid(s) => write!(f, "invalid error_page: {}", s),
            ConfigError::SizeInvalid(s) => write!(f, "invalid size '{}'", s),
            ConfigError::TryFilesInvalid(s) => write!(f, "invalid try_files: {}", s),
            ConfigError::ProxyPassInvalid(s) => write!(f, "invalid proxy_pass: {}", s),
            ConfigError::AddressInvalid(s) => write!(f, "invalid address: {}", s),
            ConfigError::UpstreamNoBlock => write!(f, "upstream directive requires a block"),
            ConfigError::UpstreamInvalid(s) => write!(f, "invalid upstream: {}", s),
            ConfigError::TimeInvalid(s) => write!(f, "invalid time value: {}", s),
            ConfigError::UnknownDirective(s) => write!(f, "unknown directive {}", s),
            ConfigError::ServerNameInvalid(s) => {
                write!(f, "server name \"{}\" is invalid", s)
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// 解析 http 块内容（调用方负责从顶层树找到 `http` 指令并传入其块）。
/// 使用默认模块注册表（组装入口——对照 ngx_modules[]）。
pub fn parse_http(block: &[Directive]) -> Result<HttpConfig, ConfigError> {
    parse_http_with(block, &default_registry())
}

/// 解析 http 块（自定义注册表：**模块组装**——增删模块即改变可用
/// 指令与阶段行为；对照 nginx 构建期 auto/modules 选择）。
pub fn parse_http_with(
    block: &[Directive],
    reg: &ModuleRegistry,
) -> Result<HttpConfig, ConfigError> {
    let mut servers = Vec::new();
    let mut access_log = None;
    let mut error_pages = Vec::new();
    let mut client_max_body_size = DEFAULT_CLIENT_MAX_BODY_SIZE;
    let mut gzip_over = GzipOverride::default();
    let mut sub_filter_over = SubFilterOverride::default();
    let mut upstreams = Vec::new();
    let mut module_kv = Vec::new();
    let mut keepalive_timeout: Option<Duration> = None;
    // 指令注册表分派（对照 ngx_conf_file 按 ngx_command_t 注册表分派；
    // 未知指令 → 报错，对照 nginx EMERG "unknown directive"）
    for d in block {
        let m = reg
            .find_command(&d.name, CmdContext::Http)
            .ok_or_else(|| unknown_directive(d))?;
        let mut scope = ScopeMut::http(HttpScope {
            servers: &mut servers,
            access_log: &mut access_log,
            error_pages: &mut error_pages,
            client_max_body_size: &mut client_max_body_size,
            gzip_over: &mut gzip_over,
            sub_filter_over: &mut sub_filter_over,
            upstreams: &mut upstreams,
            module_kv: &mut module_kv,
            keepalive_timeout: &mut keepalive_timeout,
        });
        m.apply_command(d, &mut scope, reg)?;
    }
    if servers.is_empty() {
        return Err(ConfigError::NoServer);
    }
    // http 级 gzip：缺省基值 + 本级覆盖
    let mut gzip = crate::gzip::GzipConfig::default();
    gzip_over.apply(&mut gzip);
    Ok(HttpConfig {
        servers,
        access_log,
        error_pages,
        client_max_body_size,
        gzip,
        upstreams,
        module_kv,
        keepalive_timeout,
        sub_filter: sub_filter_over,
    })
}

/// 未知指令报错（对照 nginx EMERG `unknown directive "%V"` 格式子集：
/// 指令名 + 行号；文件路径由上层报错上下文携带）。
fn unknown_directive(d: &Directive) -> ConfigError {
    ConfigError::UnknownDirective(format!("\"{}\" (line {})", d.name, d.line))
}

/// gzip 指令组解析（对照 ngx_http_gzip_module 的指令集）。
pub(crate) fn apply_gzip_directive(
    d: &Directive,
    over: &mut GzipOverride,
) -> Result<(), ConfigError> {
    match d.name.as_str() {
        "gzip" => over.enabled = Some(parse_bool_flag(d, "gzip")?),
        "gzip_types" => {
            if d.args.is_empty() {
                return Err(ConfigError::LocationNoBlockArg("gzip_types".into()));
            }
            over.types = Some(d.args.clone());
        }
        "gzip_min_length" => {
            let s = first_arg(d, "gzip_min_length")?;
            over.min_length = Some(s.parse().map_err(|_| ConfigError::SizeInvalid(s.clone()))?);
        }
        "gzip_comp_level" => {
            let s = first_arg(d, "gzip_comp_level")?;
            let n: u32 = s.parse().map_err(|_| ConfigError::SizeInvalid(s.clone()))?;
            // 对照 nginx comp_level 范围 1-9
            if n > 9 {
                return Err(ConfigError::SizeInvalid(s));
            }
            over.comp_level = Some(n);
        }
        "gzip_vary" => over.vary = Some(parse_bool_flag(d, "gzip_vary")?),
        _ => {}
    }
    Ok(())
}

/// sub_filter 指令解析（对照 ngx_http_sub_filter_module 的指令组：
/// `sub_filter string replacement;`（TAKE2）/ `sub_filter_types
/// mime...` / `sub_filter_once on|off`）。
pub(crate) fn apply_sub_filter_directive(
    d: &Directive,
    over: &mut SubFilterOverride,
) -> Result<(), ConfigError> {
    match d.name.as_str() {
        "sub_filter" => {
            if d.args.len() != 2 {
                return Err(ConfigError::LocationNoBlockArg(
                    "sub_filter requires string and replacement".into(),
                ));
            }
            let mut subs = over.subs.clone().unwrap_or_default();
            subs.push((d.args[0].clone(), d.args[1].clone()));
            over.subs = Some(subs);
        }
        "sub_filter_types" => {
            if d.args.is_empty() {
                return Err(ConfigError::LocationNoBlockArg("sub_filter_types".into()));
            }
            over.types = Some(d.args.clone());
        }
        "sub_filter_once" => {
            over.once = Some(parse_bool_flag(d, "sub_filter_once")?);
        }
        _ => {}
    }
    Ok(())
}

/// concat 指令组解析（对照 ngx_http_concat_module：`concat on|off;` /
/// `concat_files file...;` / `concat_unique on|off;` /
/// `concat_delimiter string;`）。
pub(crate) fn apply_concat_directive(
    d: &Directive,
    over: &mut ConcatOverride,
) -> Result<(), ConfigError> {
    match d.name.as_str() {
        "concat" => over.enabled = Some(parse_bool_flag(d, "concat")?),
        "concat_files" => {
            if d.args.is_empty() {
                return Err(ConfigError::LocationNoBlockArg("concat_files".into()));
            }
            over.files = Some(d.args.clone());
        }
        "concat_unique" => over.unique = Some(parse_bool_flag(d, "concat_unique")?),
        "concat_delimiter" => {
            over.delimiter = Some(first_arg(d, "concat_delimiter")?);
        }
        _ => {}
    }
    Ok(())
}

/// size 指令解析（对照 ngx_parse_size 子集）：十进制字节数 +
/// 可选 `k`/`K`/`m`/`M` 后缀（1024 进制）。
pub(crate) fn parse_size(d: &Directive, what: &str) -> Result<u64, ConfigError> {
    let s = first_arg(d, what)?;
    let (digits, mult) = match s.bytes().last() {
        Some(b'k') | Some(b'K') => (&s[..s.len() - 1], 1024u64),
        Some(b'm') | Some(b'M') => (&s[..s.len() - 1], 1024 * 1024),
        _ => (s.as_str(), 1u64),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| ConfigError::SizeInvalid(s.clone()))?;
    Ok(n.saturating_mul(mult))
}

/// error_page 指令解析（对照 ngx_http_core_module 的 error_page 处理）：
/// `error_page 404 403 [=CODE| =] target;`
/// - 前导数字参数 = 状态码列表
/// - `=CODE` / `=` → overwrite（`=` 单独 = 200）
/// - 末位参数 = target（`/uri`、`@name`、`http(s)://...`）
pub(crate) fn parse_error_page(d: &Directive) -> Result<ErrorPageConfig, ConfigError> {
    let mut codes: Vec<u16> = Vec::new();
    let mut overwrite: Option<u16> = None;
    let mut target: Option<String> = None;

    for a in &d.args {
        if target.is_some() {
            return Err(ConfigError::ErrorPageInvalid(format!(
                "unexpected argument '{}' after target",
                a
            )));
        }
        if let Some(rest) = a.strip_prefix('=') {
            overwrite = Some(if rest.is_empty() {
                200
            } else {
                rest.parse()
                    .map_err(|_| ConfigError::ErrorPageInvalid(a.clone()))?
            });
        } else if !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()) {
            codes.push(
                a.parse()
                    .map_err(|_| ConfigError::ErrorPageInvalid(a.clone()))?,
            );
        } else {
            target = Some(a.clone());
        }
    }

    if codes.is_empty() {
        return Err(ConfigError::ErrorPageInvalid("no status codes".into()));
    }
    let target = target.ok_or_else(|| ConfigError::ErrorPageInvalid("no target".into()))?;
    Ok(ErrorPageConfig {
        codes,
        overwrite,
        target,
    })
}

/// access_log 指令解析（对照 ngx_http_log_module）：
/// - `access_log off;` → None
/// - `access_log path;` → combined（缺省格式）
/// - `access_log path combined;` → Combined（M4 仅此一格式；
///   未知格式名 warn 并回退 combined）
pub(crate) fn parse_access_log(d: &Directive) -> Result<Option<AccessLogConfig>, ConfigError> {
    let first = d.args.first().map(String::as_str);
    match first {
        None => Err(ConfigError::AccessLogNoPath),
        Some("off") => Ok(None),
        Some(path) => {
            let format = match d.args.get(1).map(String::as_str) {
                None | Some("combined") => crate::access_log::AccessLogFormat::Combined,
                Some(other) => {
                    ngx_core::ngx_warn!(
                        "access_log: unknown format '{}' (M4 only supports 'combined')",
                        other
                    );
                    crate::access_log::AccessLogFormat::Combined
                }
            };
            Ok(Some(AccessLogConfig {
                path: PathBuf::from(path),
                format,
            }))
        }
    }
}

/// host[:port] 切分（对照 ngx_parse_url 子集；IPv6 `[..]` 支持）。
/// `ctx` 为报错上下文（完整指令串）。
fn split_hostport(hostport: &str, ctx: &str) -> Result<(String, u16), ConfigError> {
    let (host, port) = if hostport.starts_with('[') {
        let end = hostport
            .find(']')
            .ok_or_else(|| ConfigError::AddressInvalid(format!("unterminated '[' in '{}'", ctx)))?;
        let h = &hostport[1..end];
        let after = &hostport[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| {
                ConfigError::AddressInvalid(format!("invalid port '{}' in '{}'", p, ctx))
            })?,
            None => 80,
        };
        (h, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>().map_err(|_| {
                    ConfigError::AddressInvalid(format!("invalid port '{}' in '{}'", p, ctx))
                })?,
            ),
            None => (hostport, 80),
        }
    };
    if host.is_empty() {
        return Err(ConfigError::AddressInvalid(format!(
            "empty host in '{}'",
            ctx
        )));
    }
    Ok((host.to_string(), port))
}

/// proxy_pass 解析（对照 ngx_http_proxy_module 的 URL 子集）：
/// `http://host[:port][/uri]`；IPv6 支持 `http://[::1]:8080/x`。
pub(crate) fn parse_proxy_pass(d: &Directive) -> Result<ProxyPassConfig, ConfigError> {
    let s = first_arg(d, "proxy_pass")?;
    let rest = if let Some(r) = s.strip_prefix("http://") {
        r
    } else if s.starts_with("https://") {
        return Err(ConfigError::ProxyPassInvalid(
            "https scheme requires TLS (planned M6)".into(),
        ));
    } else {
        return Err(ConfigError::ProxyPassInvalid(format!(
            "unsupported scheme in '{}'",
            s
        )));
    };
    // URI 部分：首个 '/' 起（对照 nginx URL 切分）；其余为 host[:port]
    let (hostport, uri) = match rest.find('/') {
        Some(p) => (&rest[..p], Some(rest[p..].to_string())),
        None => (rest, None),
    };
    if hostport.is_empty() {
        return Err(ConfigError::ProxyPassInvalid(format!("no host in '{}'", s)));
    }
    let (host, port) = split_hostport(hostport, &s)?;
    Ok(ProxyPassConfig { host, port, uri })
}

/// upstream 块解析（对照 `ngx_http_upstream.c` 的 server 指令子集）：
/// `server addr[:port] [weight=N] ...;`。
///
/// M5.2 偏差记录：max_fails/fail_timeout/backups 等容错参数解析
/// 但不生效（无失败摘除机制）；weight 经加权轮询调度生效
/// （http_server `rr_pick`）。
pub(crate) fn parse_upstream(
    name: &str,
    block: &[Directive],
) -> Result<UpstreamConfig, ConfigError> {
    let mut servers = Vec::new();
    let mut ka = 0usize;
    for d in block {
        match d.name.as_str() {
            "server" => {
                let arg = first_arg(d, "server")?;
                let (host, port) = split_hostport(&arg, &format!("upstream {} {}", name, arg))?;
                let mut weight = 1u32;
                for a in &d.args[1..] {
                    if let Some(w) = a.strip_prefix("weight=") {
                        weight = w.parse::<u32>().map_err(|_| {
                            ConfigError::UpstreamInvalid(format!("invalid weight '{}'", w))
                        })?;
                        if weight == 0 {
                            return Err(ConfigError::UpstreamInvalid("weight must be >= 1".into()));
                        }
                    }
                    // max_fails/fail_timeout/backups：M5.2 解析但不用
                }
                servers.push(UpstreamServer { host, port, weight });
            }
            // 对照 ngx_http_upstream_keepalive_module 的 keepalive 指令
            "keepalive" => {
                let n: usize = first_arg(d, "keepalive")?
                    .parse()
                    .map_err(|_| ConfigError::UpstreamInvalid("invalid keepalive count".into()))?;
                ka = n;
            }
            _ => {
                ngx_core::ngx_warn!("upstream {}: ignoring unknown directive '{}'", name, d.name);
            }
        }
    }
    if servers.is_empty() {
        return Err(ConfigError::UpstreamInvalid(format!(
            "upstream '{}' has no server entries",
            name
        )));
    }
    Ok(UpstreamConfig {
        name: name.to_string(),
        servers,
        keepalive: ka,
    })
}

/// 时间值解析（对照 ngx_parse_time 子集）：`Ns`/`Nm`/`Nh`/`Nms`/
/// 裸数字（秒）。0 值合法（对照 nginx 0 = 禁用——M5.x 语义：0 即
/// 立即超时，禁用语义留后续）。
pub(crate) fn parse_time_value(s: &str, what: &str) -> Result<Duration, ConfigError> {
    let (num, mult): (&str, Duration) = if let Some(v) = s.strip_suffix("ms") {
        (v, Duration::from_millis(1))
    } else if let Some(v) = s.strip_suffix('s') {
        (v, Duration::from_secs(1))
    } else if let Some(v) = s.strip_suffix('m') {
        (v, Duration::from_secs(60))
    } else if let Some(v) = s.strip_suffix('h') {
        (v, Duration::from_secs(3600))
    } else {
        (s, Duration::from_secs(1))
    };
    let n: u32 = num
        .trim()
        .parse()
        .map_err(|_| ConfigError::TimeInvalid(format!("{}: '{}'", what, s)))?;
    Ok(mult * n)
}

/// proxy 超时指令分派（对照 proxy_connect_timeout/read/send）。
pub(crate) fn apply_proxy_timeout(
    d: &Directive,
    over: &mut ProxyTimeoutOverride,
) -> Result<(), ConfigError> {
    let what = d.name.as_str();
    let v = parse_time_value(&first_arg(d, what)?, what)?;
    match what {
        "proxy_connect_timeout" => over.connect = Some(v),
        "proxy_read_timeout" => over.read = Some(v),
        "proxy_send_timeout" => over.send = Some(v),
        _ => unreachable!(),
    }
    Ok(())
}

/// 解析 server 块（指令注册表分派——对照 parse_server 的 ngx_conf
/// 块处理；core 模块的 "server" 指令递归调用本函数）。
pub(crate) fn parse_server_with(
    block: &[Directive],
    reg: &ModuleRegistry,
) -> Result<ServerConfig, ConfigError> {
    let mut listen: Option<(SocketAddr, bool)> = None;
    let mut ssl_certificate: Option<PathBuf> = None;
    let mut ssl_certificate_key: Option<PathBuf> = None;
    let mut server_name = Vec::new();
    let mut root: Option<PathBuf> = None;
    let mut index: Option<Vec<String>> = None;
    let mut locations = Vec::new();
    let mut etag = false;
    let mut autoindex = false;
    let mut error_pages: Option<Vec<ErrorPageConfig>> = None;
    let mut client_max_body_size: Option<u64> = None;
    let mut gzip_over = GzipOverride::default();
    let mut sub_filter_over = SubFilterOverride::default();
    let mut proxy_pass: Option<ProxyPassConfig> = None;
    let mut proxy_timeout_over = ProxyTimeoutOverride::default();
    let mut keepalive_timeout: Option<Duration> = None;

    for d in block {
        let m = reg
            .find_command(&d.name, CmdContext::Server)
            .ok_or_else(|| unknown_directive(d))?;
        let mut scope = ScopeMut::server(ServerScope {
            listen: &mut listen,
            ssl_certificate: &mut ssl_certificate,
            ssl_certificate_key: &mut ssl_certificate_key,
            server_name: &mut server_name,
            root: &mut root,
            index: &mut index,
            etag: &mut etag,
            autoindex: &mut autoindex,
            error_pages: &mut error_pages,
            client_max_body_size: &mut client_max_body_size,
            gzip_over: &mut gzip_over,
            sub_filter_over: &mut sub_filter_over,
            proxy_pass: &mut proxy_pass,
            proxy_timeout: &mut proxy_timeout_over,
            locations: &mut locations,
            keepalive_timeout: &mut keepalive_timeout,
        });
        m.apply_command(d, &mut scope, reg)?;
    }

    let (listen, ssl) = listen.ok_or(ConfigError::ListenMissing)?;
    Ok(ServerConfig {
        listen,
        ssl,
        ssl_certificate,
        ssl_certificate_key,
        server_name,
        root: root.unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT)),
        index: index.unwrap_or_else(|| vec![DEFAULT_INDEX.to_string()]),
        locations,
        etag,
        autoindex,
        error_pages,
        client_max_body_size,
        gzip: gzip_over,
        sub_filter: sub_filter_over,
        proxy_pass,
        proxy_timeout: proxy_timeout_over,
        keepalive_timeout,
    })
}

/// on/off 布尔指令解析（对照 ngx_conf_parse 的 on/off flag）。
pub(crate) fn parse_bool_flag(d: &Directive, what: &str) -> Result<bool, ConfigError> {
    match d.args.first().map(String::as_str) {
        Some("on") => Ok(true),
        Some("off") => Ok(false),
        _ => Err(ConfigError::LocationNoBlockArg(what.to_string())),
    }
}

/// listen 解析（对照 ngx_listen 语义子集）：
/// - `8080` → 0.0.0.0:8080（对照 nginx 缺省地址行为）
/// - `127.0.0.1:8080` / `[::1]:8080` → 显式地址
/// - `... ssl` 参数 → TLS 标志（对照 listen ssl 参数）
pub(crate) fn parse_listen(d: &Directive) -> Result<(SocketAddr, bool), ConfigError> {
    let s = first_arg(d, "listen")?;
    let ssl = d.args[1..].iter().any(|a| a == "ssl");
    // 纯端口
    if let Ok(port) = s.parse::<u16>() {
        return Ok((SocketAddr::from(([0, 0, 0, 0], port)), ssl));
    }
    Ok((
        s.parse::<SocketAddr>()
            .map_err(|_| ConfigError::ListenInvalid(s))?,
        ssl,
    ))
}

/// 解析 location 指令（修饰符解析为结构逻辑；块内指令经注册表分派
/// ——对照 parse_location 的 ngx_conf 块处理）。
pub(crate) fn parse_location_with(
    d: &Directive,
    reg: &ModuleRegistry,
) -> Result<LocationConfig, ConfigError> {
    // 修饰符解析（对照 ngx_http_core_location 逐分支）：
    // - 双参形式（`location = /x`）：首参必须为有效修饰符，否则
    //   EMERG "invalid location modifier"
    // - 单参/多参其余形式（nginx else 分支只取 value[1]，多余参数
    //   忽略——quirk 照复刻）：粘连式前缀剥离（`=/x`、`^~/x`、
    //   `~x`、`~*x`）；否则整 token 为前缀
    if d.args.is_empty() {
        return Err(ConfigError::LocationNoPrefix);
    }
    let (kind, prefix) = if d.args.len() == 2 {
        match d.args[0].as_str() {
            "=" => (LocationKind::Exact, d.args[1].clone()),
            "^~" => (LocationKind::PreferPrefix, d.args[1].clone()),
            "~" => (LocationKind::Regex, d.args[1].clone()),
            "~*" => (LocationKind::RegexCaseInsensitive, d.args[1].clone()),
            other => {
                return Err(ConfigError::LocationInvalid(format!(
                    "invalid location modifier \"{}\"",
                    other
                )))
            }
        }
    } else {
        let token = d.args[0].as_str();
        // 顺序敏感：~* 先于 ~ 判定（对照 nginx data[0]=='~' 后查 data[1]）
        if let Some(rest) = token.strip_prefix('=') {
            (LocationKind::Exact, rest.to_string())
        } else if let Some(rest) = token.strip_prefix("^~") {
            (LocationKind::PreferPrefix, rest.to_string())
        } else if let Some(rest) = token.strip_prefix("~*") {
            (LocationKind::RegexCaseInsensitive, rest.to_string())
        } else if let Some(rest) = token.strip_prefix('~') {
            (LocationKind::Regex, rest.to_string())
        } else if let Some(rest) = token.strip_prefix('@') {
            // 命名 location（对照 ngx_http_core_location 的 '@' 分支：
            // clcf->named = 1；双参 `= @x` 形式不识别——对照 nginx
            // 修饰符分支无 '@' 检查）
            (LocationKind::Named, rest.to_string())
        } else {
            (LocationKind::Prefix, token.to_string())
        }
    };
    // 正则编译（解析期——对照 ngx_http_core_regex 的编译失败 EMERG）
    let compiled = match kind {
        LocationKind::Regex => Some(compile_regex(&prefix, false)?),
        LocationKind::RegexCaseInsensitive => Some(compile_regex(&prefix, true)?),
        _ => None,
    };
    let mut root = None;
    let mut index = None;
    let mut etag = None;
    let mut autoindex = None;
    let mut error_pages: Option<Vec<ErrorPageConfig>> = None;
    let mut client_max_body_size: Option<u64> = None;
    let mut alias: Option<PathBuf> = None;
    let mut try_files: Option<Vec<String>> = None;
    let mut gzip_over = GzipOverride::default();
    let mut sub_filter_over = SubFilterOverride::default();
    let mut concat_over = ConcatOverride::default();
    let mut proxy_pass: Option<ProxyPassConfig> = None;
    let mut proxy_timeout_over = ProxyTimeoutOverride::default();
    let mut keepalive_timeout: Option<Duration> = None;
    if let Some(block) = &d.block {
        // 指令注册表分派（对照 ngx_command_t LOC_CONF 集合）
        for inner in block {
            let m = reg
                .find_command(&inner.name, CmdContext::Location)
                .ok_or_else(|| unknown_directive(inner))?;
            let mut scope = ScopeMut::location(LocationScope {
                kind,
                prefix: prefix.clone(),
                regex: compiled.clone(),
                root: &mut root,
                index: &mut index,
                etag: &mut etag,
                autoindex: &mut autoindex,
                error_pages: &mut error_pages,
                client_max_body_size: &mut client_max_body_size,
                alias: &mut alias,
                try_files: &mut try_files,
                gzip_over: &mut gzip_over,
                sub_filter_over: &mut sub_filter_over,
                concat_over: &mut concat_over,
                proxy_pass: &mut proxy_pass,
                proxy_timeout: &mut proxy_timeout_over,
                keepalive_timeout: &mut keepalive_timeout,
            });
            m.apply_command(inner, &mut scope, reg)?;
        }
    }
    // nginx 对照校验（ngx_http_proxy_module.c 4427-4446）：正则
    // location 禁 proxy_pass URI 部分（配置期 EMERG——无 URI 时
    // loc_len=0 全 uri 透传，与本实现替换分支一致）。正则 alias
    // 已支持捕获变量展开（$1..$9——expand_alias_captures；M9 的
    // "deferred" 拒绝已由远期 backlog 批次移除）
    if matches!(
        kind,
        LocationKind::Regex | LocationKind::RegexCaseInsensitive
    ) && proxy_pass.as_ref().and_then(|pp| pp.uri.as_ref()).is_some()
    {
        return Err(ConfigError::LocationInvalid(
            "\"proxy_pass\" cannot have URI part in location given by regular expression".into(),
        ));
    }
    Ok(LocationConfig {
        kind,
        prefix,
        regex: compiled,
        root,
        index,
        etag,
        autoindex,
        error_pages,
        client_max_body_size,
        alias,
        try_files,
        gzip: gzip_over,
        sub_filter: sub_filter_over,
        concat: concat_over,
        proxy_pass,
        proxy_timeout: proxy_timeout_over,
        keepalive_timeout,
    })
}

/// try_files 参数校验（对照 ngx_http_core_module try_files 的配置期
/// 报错）：M4 支持 `$uri`、`$uri/`、`=CODE`、`/uri`；其余形式拒绝。
pub(crate) fn parse_try_files(d: &Directive) -> Result<Vec<String>, ConfigError> {
    if d.args.is_empty() {
        return Err(ConfigError::TryFilesInvalid("no arguments".into()));
    }
    for a in &d.args {
        let ok = a == "$uri"
            || a == "$uri/"
            || (a.starts_with('=')
                && !a[1..].is_empty()
                && a[1..].chars().all(|c| c.is_ascii_digit()))
            || a.starts_with('/');
        if !ok {
            return Err(ConfigError::TryFilesInvalid(format!(
                "unsupported form '{}' (M4 supports $uri, $uri/, =CODE, /uri)",
                a
            )));
        }
    }
    Ok(d.args.clone())
}

pub(crate) fn first_arg(d: &Directive, what: &str) -> Result<String, ConfigError> {
    d.args
        .first()
        .cloned()
        .ok_or_else(|| ConfigError::LocationNoBlockArg(what.to_string()))
}

/// 正则编译（对照 ngx_http_core_regex 的配置期 PCRE 编译失败 EMERG；
/// `~*` → case_insensitive）。pub(crate)：http_server 测试构造用。
pub(crate) fn compile_regex(
    pat: &str,
    case_insensitive: bool,
) -> Result<CompiledRegex, ConfigError> {
    let mut b = regex::RegexBuilder::new(pat);
    if case_insensitive {
        b.case_insensitive(true);
    }
    b.build()
        .map(CompiledRegex)
        .map_err(|e| ConfigError::LocationInvalid(format!("invalid regex '{}': {}", pat, e)))
}

/// server_name 正则缓存（对照 ngx_http_core_server_name 的配置期
/// PCRE 编译：非法模式配置期 EMERG——validate_server_names；运行期
/// 命中缓存免重复编译。大小写规则对照 nginx：模式含大写 →
/// NGX_REGEX_CASELESS）。
fn server_name_regex(pat: &str) -> Option<CompiledRegex> {
    static CACHE: OnceLock<Mutex<HashMap<String, CompiledRegex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    {
        let c = cache.lock().expect("sn regex cache");
        if let Some(re) = c.get(pat) {
            return Some(re.clone());
        }
    }
    let caseless = pat.chars().any(|c| c.is_uppercase());
    let re = compile_regex(pat, caseless).ok()?;
    cache
        .lock()
        .expect("sn regex cache")
        .insert(pat.to_string(), re.clone());
    Some(re)
}

/// server_name 配置期校验（对照 ngx_http_core_server_name：前导 `*`
/// 要求 len ≥ 3 且次字符 `.`；前导 `.` 要求 len ≥ 2；`~` 正则非空且
/// 可编译——非法 → EMERG）。
pub(crate) fn validate_server_names(names: &[String]) -> Result<(), ConfigError> {
    for n in names {
        let b = n.as_bytes();
        if !b.is_empty() && b[0] == b'*' && (n.len() < 3 || b[1] != b'.') {
            return Err(ConfigError::ServerNameInvalid(n.clone()));
        }
        if !b.is_empty() && b[0] == b'.' && n.len() < 2 {
            return Err(ConfigError::ServerNameInvalid(n.clone()));
        }
        if let Some(pat) = n.strip_prefix('~') {
            if pat.is_empty() {
                return Err(ConfigError::ServerNameInvalid(n.clone()));
            }
            let caseless = pat.chars().any(|c| c.is_uppercase());
            if compile_regex(pat, caseless).is_err() {
                return Err(ConfigError::ServerNameInvalid(n.clone()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ngx_conf::{parse, tokenize};

    fn dirs(src: &str) -> Vec<Directive> {
        parse(&tokenize(src).unwrap()).unwrap()
    }

    fn http_block(src: &str) -> Vec<Directive> {
        // src 为 http 块**内部**内容
        dirs(src)
    }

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
        assert_eq!(s.effective_root(Some(loc)), PathBuf::from("/other"));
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

    /// 命名 location：`location @name` 解析为 Named（prefix 去 '@'）；
    /// find_location 永不匹配命名 location（对照 ngx_http_named_location
    /// 仅内部重定向到达）。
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
        // URI 匹配永不返回命名 location（前缀 / 兜底命中）
        let l = cfg.find_location(s, "/zzz").unwrap();
        assert!(!matches!(l.kind, LocationKind::Named));
        assert_eq!(l.prefix, "/");
    }

    /// server_name 完整匹配语义（对照 ngx_http_find_virtual_server +
    /// ngx_hash_find_combined）：精确 > 前导通配 > 尾通配 > 正则 >
    /// 默认；大小写不敏感。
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

        // 精确胜过通配（同后缀）
        assert_eq!(names("exact.wild.example"), vec!["exact.wild.example"]);
        // 前导通配：子域匹配 + 本体匹配（对照 wc_head "both" 位）
        assert_eq!(names("www.wild.example"), vec!["*.wild.example"]);
        assert_eq!(names("a.b.wild.example"), vec!["*.wild.example"]);
        assert_eq!(names("wild.example"), vec!["*.wild.example"]);
        // 尾通配：至少一个尾标签
        assert_eq!(names("tail.anything"), vec!["tail.*"]);
        assert_eq!(
            names("tail"),
            vec!["default.srv"],
            "尾通配不匹配裸前缀（对照 ngx_hash_find_wc_tail i==len → NULL）"
        );
        // 正则（声明序；锚定模式）
        assert_eq!(names("reg.example"), vec![r"~^reg\.example$"]);
        assert_eq!(names("xreg.example"), vec!["default.srv"], "锚定不匹配");
        // 大小写不敏感（对照 ngx_strlow）
        assert_eq!(names("WWW.WILD.EXAMPLE"), vec!["*.wild.example"]);
        assert_eq!(names("Exact.Wild.Example"), vec!["exact.wild.example"]);
        // 未匹配 → 默认（第一个）
        assert_eq!(names("nope.other"), vec!["default.srv"]);
    }

    /// server_name 配置期校验（对照 ngx_http_core_server_name EMERG）：
    /// 前导 `*` 要求 `*.` 且 len ≥ 3；前导 `.` 要求 len ≥ 2；`~` 正则
    /// 非空且可编译。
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
        // 非法：前导 * 但次字符非 .
        assert!(matches!(
            ok("*example"),
            Err(ConfigError::ServerNameInvalid(_))
        ));
        // 非法：裸 *
        assert!(matches!(ok("*"), Err(ConfigError::ServerNameInvalid(_))));
        // 非法：裸 .（len < 2——对照 nginx 仅拒 len<2，".example" 合法）
        assert!(matches!(ok("."), Err(ConfigError::ServerNameInvalid(_))));
        assert!(ok(".example").is_ok(), "`.example` 合法（len ≥ 2）");
        // 非法：空正则 / 不可编译正则
        assert!(matches!(ok("~"), Err(ConfigError::ServerNameInvalid(_))));
        assert!(matches!(ok("~(["), Err(ConfigError::ServerNameInvalid(_))));
    }

    #[test]
    fn no_server_error() {
        let block = http_block("keepalive_timeout 65;");
        assert_eq!(parse_http(&block), Err(ConfigError::NoServer));
    }

    #[test]
    fn etag_autoindex_directives() {
        // 缺省 off
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.servers[0].etag);
        assert!(!cfg.servers[0].autoindex);

        // server 级 on
        let block = http_block("server { listen 80; etag on; autoindex on; }");
        let cfg = parse_http(&block).unwrap();
        assert!(cfg.servers[0].etag);
        assert!(cfg.servers[0].autoindex);

        // location 级覆盖 + 继承（server：etag on、autoindex off）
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

        // 非法 flag → 错误
        let block = http_block("server { listen 80; etag yes; }");
        assert!(parse_http(&block).is_err());
    }

    #[test]
    fn location_level_core_directives() {
        // location 级 root/index/client_max_body_size/keepalive_timeout
        // （继承语义：None = 继承上级）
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
        assert_eq!(s.effective_root(Some(alt)), PathBuf::from("/srv/alt"));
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

        // 未配置 → 全继承（server root / http 级 1m / server 级 30s）
        let plain = cfg.find_location(s, "/plain/x").unwrap();
        assert_eq!(s.effective_root(Some(plain)), PathBuf::from("/srv/base"));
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
        // 缺省 1m（对照 nginx 编译期默认）
        let block = http_block("server { listen 80; }");
        assert_eq!(
            parse_http(&block).unwrap().client_max_body_size,
            DEFAULT_CLIENT_MAX_BODY_SIZE
        );

        // 字节数 + k/m 后缀（对照 ngx_parse_size）
        let block = http_block("client_max_body_size 10; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().client_max_body_size, 10);
        let block = http_block("client_max_body_size 2k; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().client_max_body_size, 2048);
        let block = http_block("client_max_body_size 1m; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().client_max_body_size, 1_048_576);

        // server/location 继承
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

        // 非法值
        assert!(parse_http(&http_block(
            "client_max_body_size abc; server { listen 80; }"
        ))
        .is_err());
    }

    #[test]
    fn gzip_directives() {
        // 缺省：off + types 缺省 text/html + min_length 20 + level 1
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.gzip.enabled);
        assert_eq!(cfg.gzip.types, vec!["text/html"]);
        assert_eq!(cfg.gzip.min_length, 20);
        assert_eq!(cfg.gzip.comp_level, 1);
        assert!(!cfg.gzip.vary, "gzip_vary 缺省 off（对照 nginx）");

        // http 级全指令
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
        assert_eq!(cfg.gzip.types, vec!["text/plain", "text/css"]);
        assert_eq!(cfg.gzip.min_length, 100);
        assert_eq!(cfg.gzip.comp_level, 5);
        assert!(cfg.gzip.vary);

        // 三级合并：http 基值 → server 覆盖 → location 覆盖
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

        // 非法 comp_level（>9）
        assert!(parse_http(&http_block("gzip_comp_level 10; server { listen 80; }")).is_err());
    }

    #[test]
    fn sub_filter_directives() {
        // 缺省：无 subs + types 缺省 text/html + once 缺省 on
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let sf = cfg.effective_sub_filter(s, None);
        assert!(sf.subs.is_empty());
        assert_eq!(sf.types, vec!["text/html"]);
        assert!(sf.once);

        // http 级全指令（subs 声明序追加）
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

        // 三级合并：server 级 subs 整体覆盖 http 级；once 继承 http 级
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

        // 非法形式：参数 != 2 / types 无参数 / once 非布尔
        assert!(parse_http(&http_block("sub_filter foo; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("sub_filter_types; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("sub_filter_once yes2; server { listen 80; }")).is_err());
    }

    #[test]
    fn concat_directives() {
        // 缺省：全关 + unique on + delimiter 空（effective 解析）
        let ov = ConcatOverride::default();
        let eff = ov.effective();
        assert!(!eff.enabled);
        assert!(eff.files.is_empty());
        assert!(eff.unique, "concat_unique 缺省 on");
        assert_eq!(eff.delimiter, "");

        // location 级全指令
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

        // concat_unique off → 不去重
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

        // 非法形式：on/off 非布尔 / concat_files 无参数
        assert!(parse_http(&http_block(
            "server { listen 80; location /c { concat maybe; } }"
        ))
        .is_err());
        assert!(parse_http(&http_block(
            "server { listen 80; location /c { concat_files; } }"
        ))
        .is_err());

        // http/server 上下文不接受（仅 location——偏差记录）
        assert!(parse_http(&http_block("concat on; server { listen 80; }")).is_err());
    }

    #[test]
    fn try_files_directive() {
        // 常见形式：$uri $uri/ /index.html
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

        // =CODE 形式
        let block = http_block("server { listen 80; location / { try_files $uri =404; } }");
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(
            loc.try_files.clone().unwrap(),
            vec!["$uri".to_string(), "=404".to_string()]
        );

        // 非法形式（未知变量 / 无参数）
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
        // location 级 alias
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

        // 无 alias → None（root 路径）
        let block = http_block("server { listen 80; location / { root /srv; } }");
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(loc.alias, None);
    }

    #[test]
    fn error_page_directive() {
        // 基本形式：codes + target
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

        // 多码 + =CODE 覆盖
        let block = http_block("error_page 500 502 503 =503 /err.html; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let ep = &cfg.error_pages[0];
        assert_eq!(ep.codes, vec![500, 502, 503]);
        assert_eq!(ep.overwrite, Some(503));

        // 单独 = → 200
        let block = http_block("error_page 404 = /ok.html; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.error_pages[0].overwrite, Some(200));

        // server 级 + location 级继承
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

        // http 级继承（server 未配置）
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

        // 非法形式
        assert!(parse_http(&http_block("error_page /404.html; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("error_page 404; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("error_page 404 =xyz /x; server { listen 80; }")).is_err());
    }

    #[test]
    fn access_log_directive() {
        // 缺省（无指令）→ None（M4 简化：显式配置才开启）
        let block = http_block("server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().access_log, None);

        // off → None
        let block = http_block("access_log off; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().access_log, None);

        // path → combined 缺省格式
        let block = http_block("access_log logs/access.log; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.access_log,
            Some(AccessLogConfig {
                path: PathBuf::from("logs/access.log"),
                format: crate::access_log::AccessLogFormat::Combined,
            })
        );

        // 显式 combined
        let block =
            http_block("access_log /var/log/nginx/access.log combined; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.access_log.unwrap().path,
            PathBuf::from("/var/log/nginx/access.log")
        );

        // 无参数 → 错误
        let block = http_block("access_log; server { listen 80; }");
        assert_eq!(parse_http(&block), Err(ConfigError::AccessLogNoPath));
    }

    /// 未知指令 → 配置期报错（对照 nginx EMERG "unknown directive"——
    /// 旧 M3 行为为 warn 忽略；模块注册表分派后指令归属即白名单）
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

    /// 模块增删语义（注册表分派的直接后果）：
    /// - 移除 proxy 模块 → proxy_pass/upstream 成为未知指令
    /// - 移除 gzip 模块 → gzip 指令族未知
    /// - 默认注册表 → 全指令可用（keepalive_timeout 等 core 指令）
    #[test]
    fn module_removal_makes_directives_unknown() {
        use crate::modules::ModuleRegistry;

        let full = "server { listen 80; location /api { proxy_pass http://b:9000; } } gzip on;";
        assert!(parse_http(&http_block(full)).is_ok());

        // 无 proxy 模块的注册表
        let no_proxy: Vec<std::sync::Arc<dyn crate::modules::HttpModule>> =
            crate::modules::default_modules()
                .into_iter()
                .filter(|m| m.name() != "proxy")
                .collect();
        let reg = ModuleRegistry::new(no_proxy);
        let err = parse_http_with(&http_block(full), &reg).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnknownDirective(_))
                && err.to_string().contains("proxy_pass"),
            "{:?}",
            err
        );

        // 无 gzip 模块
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

    /// keepalive_timeout：注册指令语法校验通过、值不强制（留后续）；
    /// 非法时间值仍报错（对照 ngx_conf_set_msec_slot）
    #[test]
    fn keepalive_timeout_registered() {
        let block = http_block("keepalive_timeout 65;\nserver { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.keepalive_timeout, Some(Duration::from_secs(65)));
        let bad = http_block("keepalive_timeout abc;\nserver { listen 80; }");
        assert!(parse_http(&bad).is_err());
    }

    /// keepalive_timeout 三级继承（对照 ngx_conf_merge：location →
    /// server → http；全未配置 → 缺省 75s）。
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
        // 全未配置 → 缺省 75s（对照 nginx NGX_HTTP_KEEPALIVE_TIMEOUT）
        let block2 = http_block("server { listen 80; }");
        let cfg2 = parse_http(&block2).unwrap();
        assert_eq!(
            cfg2.effective_keepalive_timeout(&cfg2.servers[0], None),
            Duration::from_secs(75)
        );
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
        // 无端口 → 缺省 80（对照 ngx_parse_url）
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
        // location 覆盖 server
        assert_eq!(
            s.effective_proxy_pass(Some(loc_a)).unwrap().host,
            "loc-level"
        );
        // location 未配置 → 继承 server（对照 merge 语义）
        assert_eq!(
            s.effective_proxy_pass(Some(loc_b)).unwrap().host,
            "server-level"
        );
        assert_eq!(s.effective_proxy_pass(None).unwrap().host, "server-level");
    }

    #[test]
    fn proxy_pass_invalid_forms() {
        // https 留 M6（需 TLS）
        let block = http_block("server { listen 80; location /a { proxy_pass https://b/; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ProxyPassInvalid(_))
        ));
        // 未知 scheme
        let block = http_block("server { listen 80; location /a { proxy_pass ftp://b/; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ProxyPassInvalid(_))
        ));
        // 非法端口（split_hostport → AddressInvalid）
        let block = http_block("server { listen 80; location /a { proxy_pass http://b:xxx/; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::AddressInvalid(_))
        ));
        // 空 host（hostport 空 → ProxyPassInvalid 前置检查）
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
        // keepalive 缺省 0（对照 nginx 须显式配置）
        assert_eq!(u.keepalive, 0);
        // 组名查找
        assert_eq!(cfg.find_upstream("backend"), Some(0));
        assert_eq!(cfg.find_upstream("other"), None);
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
        // location 覆盖 server（逐指令继承）
        let ta = s.effective_proxy_timeouts(Some(loc("/a")));
        assert_eq!(ta.connect, Duration::from_secs(5));
        assert_eq!(ta.read, Duration::from_millis(100));
        assert_eq!(ta.send, DEFAULT_PROXY_TIMEOUT);
        // location 未配置字段 → 继承 server
        let tc = s.effective_proxy_timeouts(Some(loc("/c")));
        assert_eq!(tc.read, Duration::from_secs(30));
        // 无 location → 继承 server 级指令
        let td = s.effective_proxy_timeouts(None);
        assert_eq!(td.connect, Duration::from_secs(5));
        assert_eq!(td.read, Duration::from_secs(30));
        assert_eq!(td.send, DEFAULT_PROXY_TIMEOUT);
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
        // 无 ssl 参数 → false
        let block = http_block("server { listen 8080; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.servers[0].ssl);
    }

    #[test]
    fn upstream_invalid_forms() {
        // 无块
        let block = http_block("upstream x; server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamNoBlock)
        ));
        // 空组（无 server）
        let block = http_block("upstream x { } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamInvalid(_))
        ));
        // weight=0 / 非法
        let block = http_block("upstream x { server 1.2.3.4:80 weight=0; } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamInvalid(_))
        ));
        let block =
            http_block("upstream x { server 1.2.3.4:80 weight=abc; } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamInvalid(_))
        ));
        // 非法地址端口
        let block = http_block("upstream x { server 1.2.3.4:xxx; } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::AddressInvalid(_))
        ));
    }

    /// location 修饰符语法解析（对照 `location [=|~|~*|^~] pattern`）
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

    /// 粘连式修饰符（对照 ngx_http_core_location 单参分支：`=/x`、
    /// `^~/x`、`~x`、`~*x`）与双参形式非法修饰符 EMERG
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

        // 双参形式非法修饰符 → EMERG（对照 "invalid location modifier"：
        // `location /foo bar` 的 mod 分支拒绝）
        let block = http_block("server { listen 8080; location /foo bar { } }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::LocationInvalid(_)));
        assert!(e.to_string().contains("invalid location modifier"));
    }

    /// location 选择算法（对照 ngx_http_core_find_location：精确 >
    /// ^~ 前缀（跳过正则）> 声明序首个正则 > 最长前缀）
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
        // 精确即刻胜出
        assert_eq!(find("/exact").as_deref(), Some("/exact"));
        // ^~ 最长前缀跳过正则（对照 noregex）
        assert_eq!(find("/priv/a.php").as_deref(), Some("/priv/"));
        // 声明序首个正则命中（\.php$ 先于 img$）
        assert_eq!(find("/a.php").as_deref(), Some(r"\.php$"));
        assert_eq!(find("/b.img").as_deref(), Some("img$"));
        // 正则优先于普通前缀（无前缀 ^~ 时）
        assert_eq!(find("/dir/x.php").as_deref(), Some(r"\.php$"));
        // 无正则命中 → 最长前缀
        assert_eq!(find("/dir/x").as_deref(), Some("/dir/"));
        assert_eq!(find("/other").as_deref(), Some("/"));
    }

    /// ~* 大小写不敏感匹配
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
        // 对照：~ 大小写敏感
        let block = http_block("server { listen 8080; location ~ PNG$ { } location / { } }");
        let cfg = parse_http(&block).unwrap();
        let find = |uri: &str| {
            cfg.find_location(&cfg.servers[0], uri)
                .map(|l| l.prefix.clone())
        };
        assert_eq!(find("/a.png").as_deref(), Some("/"));
        assert_eq!(find("/a.PNG").as_deref(), Some("PNG$"));
    }

    /// 正则 location 配置期校验（对照 nginx EMERG 语义）：
    /// 非法正则 / proxy_pass URI 部分拒绝；alias 捕获变量已支持
    #[test]
    fn location_regex_errors() {
        // 非法正则（"*" 非有效 pattern）
        let block = http_block("server { listen 8080; location ~ * { } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::LocationInvalid(_))
        ));
        // regex + proxy_pass URI 部分（对照 ngx_http_proxy_module 4427-4446）
        let block = http_block(
            "server { listen 8080; location ~ /x$ { proxy_pass http://127.0.0.1:9/; } }",
        );
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::LocationInvalid(_)));
        assert!(e.to_string().contains("cannot have URI part"));
        // regex + alias：捕获变量展开已实现（$1..$9）——解析合法
        let block =
            http_block("server { listen 8080; location ~ ^/x/(\\d+)$ { alias /tmp/$1.dat; } }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.servers[0].locations[0].alias.as_deref(),
            Some(std::path::Path::new("/tmp/$1.dat"))
        );
        // 单参退化形式：`location = { }` → nginx else 分支语义（空
        // 精确 pattern）——照复刻接受（对照 data[0]=='=' 剥离）
        let block = http_block("server { listen 8080; location = { } }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers[0].locations[0].kind, LocationKind::Exact);
        assert_eq!(cfg.servers[0].locations[0].prefix, "");
    }

    /// regex location 无 URI 部分 proxy_pass：全 uri 透传（对照
    /// loc_len=0 语义——替换分支不可达，解析合法）
    #[test]
    fn regex_location_proxy_no_uri_ok() {
        let block =
            http_block("server { listen 8080; location ~ /x$ { proxy_pass http://127.0.0.1:9; } }");
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(loc.kind, LocationKind::Regex);
        assert!(loc.proxy_pass.as_ref().unwrap().uri.is_none());
    }
}

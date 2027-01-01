//! Server/location configuration and name matching: `ServerConfig`,
//! `LocationConfig`/`LocationKind`, compiled regexes, the server-name
//! matching order (exact > leading wildcard > trailing wildcard >
//! regex > default), and the regex-compile helpers shared with the
//! parse side and SNI.
//!
//! Mirrors nginx's `ngx_http_core_srv_conf_t` / `ngx_http_core_loc_conf_t`
//! fields (`src/http/ngx_http_core_module.c`) and the name-matching loop
//! in `ngx_http_find_virtual_server` (`src/http/ngx_http_request.c`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use super::error::ConfigError;
use super::types::{
    ConcatOverride, ErrorPageConfig, FastcgiConf, GzipOverride, ImsMode, ProxyPassConfig,
    ProxyTimeoutOverride, ProxyTimeouts, ResolverConfig, SubFilterOverride, DEFAULT_PROXY_TIMEOUT,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub server_name: Vec<String>,
    /// The `default_server` flag of `server_name` (mirrors
    /// ngx_http_core_server_name's default_server — the flagged
    /// server wins the per-address default over declaration order)
    pub default_server: bool,
    pub root: PathBuf,
    pub index: Vec<String>,
    pub locations: Vec<LocationConfig>,
    /// The `etag` directive (mirrors ngx_http_core_module's etag,
    /// default off)
    pub etag: bool,
    /// `if_modified_since` directive (mirrors
    /// ngx_http_core_module if_modified_since, contexts
    /// main/server/location; `None` = inherit)
    pub if_modified_since: Option<ImsMode>,
    /// The `autoindex` directive (mirrors ngx_http_autoindex_module,
    /// default off)
    pub autoindex: bool,
    /// Server-level `error_page` (`None` = inherit from http level;
    /// merge semantics)
    pub error_pages: Option<Vec<ErrorPageConfig>>,
    /// Server-level `client_max_body_size` (`None` = inherit)
    pub client_max_body_size: Option<u64>,
    /// Server-level gzip override (mirrors the
    /// ngx_http_gzip_module directive group)
    pub gzip: GzipOverride,
    /// Server-level `proxy_pass` (mirrors ngx_http_proxy_module
    /// NGX_HTTP_SRV_CONF)
    pub proxy_pass: Option<ProxyPassConfig>,
    /// Server-level FastCGI configuration (`fastcgi_pass` /
    /// `fastcgi_param`; mirrored at location level with the location
    /// override semantics below)
    pub fastcgi: FastcgiConf,
    /// Server-level proxy timeout override (proxy_*_timeout
    /// NGX_HTTP_SRV_CONF)
    pub proxy_timeout: ProxyTimeoutOverride,
    /// `listen ... ssl` (mirrors ngx_http_ssl_module
    /// NGX_HTTP_SRV_CONF)
    pub ssl: bool,
    /// `listen ... reuseport` (mirrors ngx_listening_t.reuseport —
    /// SO_REUSEPORT on the listening socket)
    pub reuseport: bool,
    /// ssl_certificate path (PEM; mirrors the ssl_certificate
    /// directive)
    pub ssl_certificate: Option<PathBuf>,
    /// ssl_certificate_key path (PEM; mirrors the
    /// ssl_certificate_key directive)
    pub ssl_certificate_key: Option<PathBuf>,
    /// Server-level `keepalive_timeout` (`None` = inherit from http
    /// level)
    pub keepalive_timeout: Option<Duration>,
    /// Server-level `client_header_timeout` (`None` = inherit from
    /// http level)
    pub client_header_timeout: Option<Duration>,
    /// `sendfile on|off` (mirrors ngx_http_core_module's sendfile;
    /// default off — nginx's default semantics; gates splice zero-copy)
    pub sendfile: Option<bool>,
    /// `proxy_intercept_errors` (mirrors ngx_http_proxy_module —
    /// http/server/location three-level merge; `None` = unset →
    /// default off, ngx_http_proxy_module.c:3943-3944)
    pub proxy_intercept_errors: Option<bool>,
    /// Server-level sub_filter override (mirrors
    /// ngx_http_sub_filter_module)
    pub sub_filter: SubFilterOverride,
    /// Server-level `resolver` (`None` = inherit from http level;
    /// mirrors ngx_http_core_module resolver NGX_HTTP_SRV_CONF)
    pub resolver: Option<ResolverConfig>,
    /// Server-level `resolver_timeout` (`None` = inherit)
    pub resolver_timeout: Option<Duration>,
    /// Server-level `max_ranges` (`None` = inherit)
    pub max_ranges: Option<u64>,
    /// Server-level `proxy_next_upstream` FT bitmask (`None` =
    /// inherit; repeated directives OR-accumulate — mirrors
    /// ngx_http_upstream_module)
    pub next_upstream: Option<u32>,
    /// Server-level `proxy_next_upstream_tries` (`None` = inherit)
    pub next_upstream_tries: Option<u32>,
    /// Server-level `proxy_next_upstream_timeout` (`None` = inherit)
    pub next_upstream_timeout: Option<Duration>,
}

/// Location match kind (mirrors nginx's
/// `location [=|~|~*|^~] pattern` modifier syntax — the LMT type
/// subset from ngx_http_core_module.c; the named location `@name`
/// is unsupported).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationKind {
    /// `location /path` — prefix match (longest wins)
    Prefix,
    /// `location = /path` — exact match (wins immediately, mirrors
    /// the NGX_OK branch)
    Exact,
    /// `location ^~ /path` — prefix match that skips regex
    /// locations (mirrors noregex)
    PreferPrefix,
    /// `location ~ pattern` — regex (case-sensitive; first hit in
    /// declaration order wins)
    Regex,
    /// `location ~* pattern` — regex (case-insensitive)
    RegexCaseInsensitive,
    /// `location @name` — named location (mirrors clcf->named: never
    /// matched by URI; only reached via internal redirect —
    /// error_page @name / try_files @name, mirroring
    /// ngx_http_named_location: keeps the original URI and swaps
    /// loc_conf)
    Named,
}

/// A compiled-regex wrapper (regex::Regex does not implement
/// PartialEq/Eq — compares the pattern source via as_str manually;
/// Clone/Debug are delegated).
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
    /// Capture groups ($1..$n — mirrors r->captures; group 0 is
    /// excluded, index N-1 ↔ $N).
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
    /// Match kind (=/~/~*/^~ modifiers supported; default Prefix)
    pub kind: LocationKind,
    /// Pattern text (prefix/exact/^~: a URI prefix — alias/proxy
    /// prefix replacement uses prefix.len(), mirroring
    /// plcf->location.len; regex: the pattern source — regex
    /// locations forbid a proxy_pass URI part (mirrors the nginx
    /// EMERG), so the replacement branch is unreachable for regex)
    pub prefix: String,
    /// Compiled regex (only for Regex/RegexCaseInsensitive; compiled
    /// at parse time, failure → ConfigError::LocationInvalid)
    pub regex: Option<CompiledRegex>,
    /// Override of the server-level root (`None` = inherit)
    pub root: Option<PathBuf>,
    /// Override of the server-level index (`None` = inherit)
    pub index: Option<Vec<String>>,
    /// Override of the server-level etag (`None` = inherit)
    pub etag: Option<bool>,
    /// Override of the server-level `if_modified_since`
    /// (`None` = inherit)
    pub if_modified_since: Option<ImsMode>,
    /// Override of the server-level autoindex (`None` = inherit)
    pub autoindex: Option<bool>,
    /// Override of the server-level error_page (`None` = inherit;
    /// merge: if the location sets none, the parent level is
    /// inherited whole — no per-item merge)
    pub error_pages: Option<Vec<ErrorPageConfig>>,
    /// Override of the server-level client_max_body_size
    /// (`None` = inherit)
    pub client_max_body_size: Option<u64>,
    /// The `alias` path (NGX_HTTP_LOC_CONF: location level only;
    /// semantics: strip the location prefix length from the uri and
    /// append this path — mirrors the uri[alias..] replacement in
    /// ngx_http_map_uri_to_path)
    pub alias: Option<PathBuf>,
    /// The `try_files` argument list (mirrors the ngx_http_try_files
    /// phase; location level only). Supported forms: `$uri`,
    /// `$uri/`, `=CODE`, `/uri` (last position = internal-redirect
    /// fallback); other variables deferred.
    pub try_files: Option<Vec<String>>,
    /// Location-level gzip override
    pub gzip: GzipOverride,
    /// Location-level `proxy_pass` (NGX_HTTP_LOC_CONF: overrides the
    /// server level)
    pub proxy_pass: Option<ProxyPassConfig>,
    /// Location-level FastCGI configuration (NGX_HTTP_LOC_CONF:
    /// `fastcgi_pass` overrides the server level; `fastcgi_param`
    /// entries append to the inherited ones)
    pub fastcgi: FastcgiConf,
    /// Location-level proxy timeout override (NGX_HTTP_LOC_CONF)
    pub proxy_timeout: ProxyTimeoutOverride,
    /// Location-level `keepalive_timeout` (`None` = inherit from the
    /// parent level)
    pub keepalive_timeout: Option<Duration>,
    /// Location-level `client_header_timeout` (`None` = inherit from
    /// the parent level)
    pub client_header_timeout: Option<Duration>,
    /// `sendfile on|off` (mirrors ngx_http_core_module's sendfile;
    /// default off — nginx's default semantics; gates splice zero-copy)
    pub sendfile: Option<bool>,
    /// `proxy_intercept_errors` (mirrors ngx_http_proxy_module —
    /// http/server/location three-level merge; `None` = unset →
    /// default off, ngx_http_proxy_module.c:3943-3944)
    pub proxy_intercept_errors: Option<bool>,
    /// Location-level sub_filter override (mirrors
    /// ngx_http_sub_filter_module)
    pub sub_filter: SubFilterOverride,
    /// Location-level `resolver` (`None` = inherit; mirrors
    /// ngx_http_core_module resolver NGX_HTTP_LOC_CONF)
    pub resolver: Option<ResolverConfig>,
    /// Location-level `resolver_timeout` (`None` = inherit)
    pub resolver_timeout: Option<Duration>,
    /// Location-level `max_ranges` (`None` = inherit)
    pub max_ranges: Option<u64>,
    /// Location-level `proxy_next_upstream` FT bitmask (`None` =
    /// inherit)
    pub next_upstream: Option<u32>,
    /// Location-level `proxy_next_upstream_tries` (`None` = inherit)
    pub next_upstream_tries: Option<u32>,
    /// Location-level `proxy_next_upstream_timeout` (`None` =
    /// inherit)
    pub next_upstream_timeout: Option<Duration>,
    /// Location-level concat directive group (mirrors
    /// ngx_http_concat_module; location level only — see
    /// ConcatOverride for the deviation)
    pub concat: ConcatOverride,
}

impl ServerConfig {
    /// Resolve the effective root after location inheritance.
    /// Borrowed zero-copy per request cycle (the config outlives the
    /// request; cf. the nginx loc_conf pointer semantics).
    pub fn effective_root<'a>(&'a self, loc: Option<&'a LocationConfig>) -> &'a Path {
        loc.and_then(|l| l.root.as_deref())
            .unwrap_or(self.root.as_path())
    }

    /// Effective index list (borrowed zero-copy per request cycle —
    /// same inheritance order as [`effective_root`]).
    pub fn effective_index<'a>(&'a self, loc: Option<&'a LocationConfig>) -> &'a [String] {
        loc.and_then(|l| l.index.as_deref())
            .unwrap_or(self.index.as_slice())
    }

    /// `etag` directive inheritance (mirrors
    /// ngx_conf_merge_uint_value semantics).
    pub fn effective_etag(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.etag).unwrap_or(self.etag)
    }

    /// `autoindex` directive inheritance.
    pub fn effective_autoindex(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.autoindex).unwrap_or(self.autoindex)
    }

    /// Proxy timeout inheritance (per-directive ngx_conf_merge:
    /// location field → server field → default 60s).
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

    /// `proxy_pass` inheritance (NGX_HTTP_LOC_CONF merge: location
    /// overrides server).
    pub fn effective_proxy_pass<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a ProxyPassConfig> {
        loc.and_then(|l| l.proxy_pass.as_ref())
            .or(self.proxy_pass.as_ref())
    }

    /// FastCGI target inheritance (location overrides server —
    /// mirrors the NGX_HTTP_LOC_CONF merge of ngx_http_fastcgi_module).
    pub fn effective_fastcgi_pass<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a str> {
        loc.and_then(|l| l.fastcgi.pass.as_deref())
            .or(self.fastcgi.pass.as_deref())
    }

    /// FastCGI parameter merge (server-level entries first, location
    /// entries appended — v1 simplification of the vendor's
    /// ngx_conf_merge array inheritance).
    pub fn effective_fastcgi_params(&self, loc: Option<&LocationConfig>) -> Vec<(String, String)> {
        let mut v = self.fastcgi.params.clone();
        if let Some(l) = loc {
            v.extend(l.fastcgi.params.iter().cloned());
        }
        v
    }

    /// FastCGI split-path-info inheritance (location overrides server —
    /// cf. the vendor's merge: `split_regex == NULL → prev`).
    pub fn effective_fastcgi_split<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a CompiledRegex> {
        loc.and_then(|l| l.fastcgi.split.as_ref())
            .or(self.fastcgi.split.as_ref())
    }

    /// FastCGI index inheritance (location overrides server — cf. the
    /// vendor's `ngx_conf_merge_str_value(conf->index, prev->index, "")`).
    pub fn effective_fastcgi_index<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a str> {
        loc.and_then(|l| l.fastcgi.index.as_deref())
            .or(self.fastcgi.index.as_deref())
    }

    /// FastCGI phase-timeout resolution (per-directive location →
    /// server inheritance — mirrors effective_proxy_timeouts; unset
    /// phases fall back to the 60s default).
    pub fn effective_fastcgi_timeouts(&self, loc: Option<&LocationConfig>) -> ProxyTimeouts {
        let pick =
            |lf: Option<Duration>, sf: Option<Duration>| lf.or(sf).unwrap_or(DEFAULT_PROXY_TIMEOUT);
        let lf = loc.map(|l| &l.fastcgi.timeouts);
        ProxyTimeouts {
            connect: pick(lf.and_then(|o| o.connect), self.fastcgi.timeouts.connect),
            read: pick(lf.and_then(|o| o.read), self.fastcgi.timeouts.read),
            send: pick(lf.and_then(|o| o.send), self.fastcgi.timeouts.send),
        }
    }

    /// FastCGI keep-connection resolution (location → server
    /// inheritance; default off).
    pub fn effective_fastcgi_keep_conn(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.fastcgi.keep_conn)
            .or(self.fastcgi.keep_conn)
            .unwrap_or(false)
    }

    /// `client_max_body_size` inheritance.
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

/// Exact/wildcard name matching (mirrors the ngx_hash_find_combined
/// order and ngx_hash_find_wc_head/wc_tail semantics): exact >
/// leading wildcard
/// `*.suffix` (**longest suffix wins** — mirrors wc_head's
/// longest-suffix hash chain: for a.b.example.com, `*.b.example.com`
/// beats `*.example.com`/`*.com`) > trailing wildcard `prefix.*`
/// (longest prefix wins — mirrors wc_tail chaining). Returns the index
/// of the first hit; None = no match. Case-insensitive on ASCII
/// letters (mirrors the ngx_strlow A-Z range) — direct
/// zero-allocation comparison, no intermediate lowercase copies on
/// the request path.
pub fn match_wildcard_names<'a, I>(names: I, host: &str) -> Option<usize>
where
    I: IntoIterator<Item = &'a [String]>,
{
    // single pass collecting the three match classes — the priority
    // order is applied at return time (exact > leading > trailing)
    let mut exact: Option<usize> = None;
    let mut lead_best: Option<(usize, usize)> = None; // (idx, suffix length)
    let mut tail_best: Option<(usize, usize)> = None; // (idx, prefix length)
    for (i, ns) in names.into_iter().enumerate() {
        for n in ns.iter() {
            // 1. exact match (first hit wins)
            if exact.is_none() && n.eq_ignore_ascii_case(host) {
                exact = Some(i);
            }
            // 2. leading wildcard (longest suffix wins; `*.suffix` matches
            // suffix itself and subdomains)
            if let Some(suffix) = n.strip_prefix("*.") {
                if !suffix.is_empty()
                    && (ci_eq(host, suffix) || ci_ends_with_dot(host, suffix))
                    && lead_best.map(|(_, bl)| suffix.len() > bl).unwrap_or(true)
                {
                    lead_best = Some((i, suffix.len()));
                }
            }
            // 3. trailing wildcard (longest prefix wins; requires at least
            // one trailing label — cf. ngx_hash_find_wc_tail i==len → NULL)
            if let Some(prefix) = n.strip_suffix(".*") {
                if !prefix.is_empty()
                    && ci_starts_with_dot(host, prefix)
                    && tail_best.map(|(_, bl)| prefix.len() > bl).unwrap_or(true)
                {
                    tail_best = Some((i, prefix.len()));
                }
            }
        }
    }
    if exact.is_some() {
        return exact;
    }
    if let Some((i, _)) = lead_best {
        return Some(i);
    }
    tail_best.map(|(i, _)| i)
}

/// Port-stripped host for name matching (mirrors ngx_http_validate_host's
/// truncation rules: the first `:` outside an IPv6 literal ends the host;
/// `[::1]:port` keeps the bracketed address and drops everything after
/// `]`; a single trailing dot is dropped). Matching-only — stored header
/// values stay raw (cf. $http_host keeping the port). Malformed-host
/// validation (the DECLINED → 400 path) is not implemented — an empty
/// stripped value falls back to the default server instead.
pub fn strip_host_port(host: &str) -> &str {
    let mut literal = false;
    let mut end = host.len();
    for (i, b) in host.bytes().enumerate() {
        match b {
            b'[' if i == 0 => literal = true,
            b']' if literal => {
                end = i + 1;
                break;
            }
            b':' if !literal => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    if end > 0 && host.as_bytes()[end - 1] == b'.' {
        end -= 1;
    }
    &host[..end]
}

/// ASCII case-insensitive string equality (mirrors the ngx_strlow
/// A-Z range — zero-allocation comparison).
fn ci_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .all(|(x, y)| x.eq_ignore_ascii_case(&y))
}

/// `hay` ends with `.` + `suffix` (case-insensitive; `.` is the
/// literal label separator — cf. the lowercase-then-ends_with check
/// without the intermediate `format!` allocation).
fn ci_ends_with_dot(hay: &str, suffix: &str) -> bool {
    if hay.len() <= suffix.len() {
        return false;
    }
    let start = hay.len() - suffix.len() - 1;
    hay.as_bytes()[start] == b'.' && ci_eq(&hay[start + 1..], suffix)
}

/// `hay` starts with `prefix` + `.` (case-insensitive — mirror of
/// [`ci_ends_with_dot`]).
fn ci_starts_with_dot(hay: &str, prefix: &str) -> bool {
    if hay.len() <= prefix.len() {
        return false;
    }
    hay.as_bytes()[prefix.len()] == b'.' && ci_eq(&hay[..prefix.len()], prefix)
}

/// Regex compilation (mirrors ngx_http_core_regex's config-time PCRE
/// compile-failure EMERG; `~*` → case_insensitive). pub(crate): used
/// by http_server test construction.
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

/// server_name regex cache (mirrors ngx_http_core_server_name's
/// config-time PCRE compilation: invalid patterns EMERG at config
/// time — validate_server_names; at runtime the cache hit avoids
/// recompilation). Case rule mirrors nginx: a pattern containing
/// uppercase → NGX_REGEX_CASELESS.
pub(crate) fn server_name_regex(pat: &str) -> Option<CompiledRegex> {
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

/// server_name config-time validation (mirrors
/// ngx_http_core_server_name: a leading `*` requires len ≥ 3 with
/// `.` as the next character; a leading `.` requires len ≥ 2; a `~`
/// regex must be non-empty and compilable — invalid → EMERG).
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

//! Root http-level config (`HttpConfig`): effective-value resolution
//! through the http/server/location override chain, and the
//! server/upstream/location lookup hot paths.
//!
//! Mirrors nginx's merge-configuration family (`ngx_http_core_merge_srv_conf`
//! / `ngx_http_core_merge_loc_conf` in `src/http/ngx_http_core_module.c`)
//! and virtual-server selection (`ngx_http_find_virtual_server` in
//! `src/http/ngx_http_request.c`).

use std::time::Duration;

use super::server::{
    match_wildcard_names, server_name_regex, strip_host_port, LocationConfig, LocationKind,
    ServerConfig,
};
use super::types::{
    AccessLogConfig, ErrorPageConfig, ImsMode, NextUpstreamPolicy, ResolverConfig,
    SubFilterEffective, SubFilterOverride, UpstreamConfig,
};
use super::{DEFAULT_CLIENT_HEADER_TIMEOUT, DEFAULT_KEEPALIVE_TIMEOUT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    pub servers: Vec<ServerConfig>,
    /// Access log (mirrors ngx_http_log_module; http-level directive
    /// only, `None` = disabled). nginx enables it by default
    /// (logs/access.log, combined) — this project is opt-in;
    /// aligning the default behavior is deferred.
    pub access_log: Option<AccessLogConfig>,
    /// `log_format` definitions (mirrors ngx_http_log_module's
    /// format hash — declaration order; duplicate names rejected;
    /// "combined" is the built-in fallback when a name is unknown)
    pub log_formats: Vec<(String, crate::access_log::LogFormat)>,
    /// http-level `error_page` (mirrors ngx_http_core_module's
    /// error_page; server/location inherit this level when unset)
    pub error_pages: Vec<ErrorPageConfig>,
    /// http-level `client_max_body_size` (mirrors
    /// ngx_http_core_module, default 1m; server/location inherit
    /// this value when unset)
    pub client_max_body_size: u64,
    /// http-level gzip config (mirrors ngx_http_gzip_module defaults;
    /// server/location levels partially override via
    /// `GzipOverride`)
    pub gzip: crate::gzip::GzipConfig,
    /// Upstream group list (mirrors ngx_http_upstream_module; when a
    /// `proxy_pass` host matches a group name, targets are picked
    /// round-robin)
    pub upstreams: Vec<UpstreamConfig>,
    /// Extension slot for custom modules (key/value pairs; http
    /// level). A stand-in for nginx's `void *` conf slot — built-in
    /// modules use typed fields, custom modules pass config through
    /// here; deviation recorded in docs/modules.md
    pub module_kv: Vec<(String, String)>,
    /// http-level `keepalive_timeout` (mirrors
    /// ngx_http_core_module; `None` = unset → default 75s idle
    /// enforcement — nginx's default)
    pub keepalive_timeout: Option<Duration>,
    /// http-level `client_header_timeout` (mirrors
    /// ngx_http_core_module; `None` = unset → default 60s request
    /// wait enforcement — ngx_http_core_module.c:3497)
    pub client_header_timeout: Option<Duration>,
    /// `sendfile on|off` (mirrors ngx_http_core_module's sendfile;
    /// default off — nginx's default semantics; gates splice zero-copy)
    pub sendfile: Option<bool>,
    /// `proxy_intercept_errors` (mirrors ngx_http_proxy_module —
    /// http/server/location three-level merge; `None` = unset →
    /// default off, ngx_http_proxy_module.c:3943-3944)
    pub proxy_intercept_errors: Option<bool>,
    /// http(main)-level `if_modified_since` (mirrors
    /// NGX_HTTP_IMS_EXACT default — exact comparison)
    pub if_modified_since: ImsMode,
    /// http-level sub_filter override (mirrors
    /// ngx_http_sub_filter_module)
    pub sub_filter: SubFilterOverride,
    /// http(main)-level `resolver` (mirrors
    /// ngx_http_core_module resolver, NGX_HTTP_MAIN_CONF; `None` =
    /// unset → dynamic proxy names fall back to the system
    /// resolver — deviation recorded in docs)
    pub resolver: Option<ResolverConfig>,
    /// http-level `resolver_timeout` (mirrors
    /// ngx_conf_set_msec_slot default 30000ms —
    /// ngx_http_core_module.c:3865)
    pub resolver_timeout: Option<Duration>,
    /// http-level `max_ranges` (mirrors ngx_http_core_module's
    /// max_ranges; default NGX_MAX_INT32_VALUE —
    /// [DEFAULT_MAX_RANGES]; 0 disables range processing)
    pub max_ranges: u64,
    /// http-level `proxy_next_upstream` FT bitmask (default
    /// error|timeout — mirrors nginx's default)
    pub next_upstream: u32,
    /// http-level `proxy_next_upstream_tries` (0 = unlimited)
    pub next_upstream_tries: u32,
    /// http-level `proxy_next_upstream_timeout` (0 = unlimited)
    pub next_upstream_timeout: Duration,
}

impl HttpConfig {
    /// Three-level `error_page` resolution (ngx_conf_merge: if the
    /// location sets none → server → http level, inherited whole).
    pub fn effective_error_pages<'a>(
        &'a self,
        server: &'a ServerConfig,
        loc: Option<&'a LocationConfig>,
    ) -> &'a [ErrorPageConfig] {
        loc.and_then(|l| l.error_pages.as_deref())
            .or(server.error_pages.as_deref())
            .unwrap_or(self.error_pages.as_slice())
    }

    /// Three-level gzip resolution (per-directive ngx_conf_merge:
    /// http base → server override → location override).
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

    /// Three-level sub_filter resolution (ngx_conf_merge: http base
    /// → server override → location override; defaults types =
    /// ["text/html"], once = true — mirroring
    /// ngx_http_sub_filter_module's defaults).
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

    /// Three-level `if_modified_since` resolution (location →
    /// server → http(main) level; default Exact — nginx 1.27.4).
    pub fn effective_ims(&self, server: &ServerConfig, loc: Option<&LocationConfig>) -> ImsMode {
        loc.and_then(|l| l.if_modified_since)
            .or(server.if_modified_since)
            .unwrap_or(self.if_modified_since)
    }

    /// Three-level `resolver` resolution (location → server →
    /// http(main); ngx_conf_merge semantics — whole-config
    /// inheritance, no per-address merge). The result is cloned:
    /// resolution runs off the worker-level snapshot, so the
    /// main-level list is what the DNS thread actually queries
    /// (deviation recorded in http_server.rs).
    pub fn effective_resolver(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Option<ResolverConfig> {
        loc.and_then(|l| l.resolver.clone())
            .or_else(|| server.resolver.clone())
            .or_else(|| self.resolver.clone())
    }

    /// Three-level `resolver_timeout` resolution (default 30s —
    /// mirrors the ngx_conf_set_msec_slot initial value
    /// 30000ms, ngx_http_core_module.c:3865-3866).
    pub fn effective_resolver_timeout(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Duration {
        loc.and_then(|l| l.resolver_timeout)
            .or(server.resolver_timeout)
            .or(self.resolver_timeout)
            .unwrap_or(Duration::from_secs(30))
    }

    /// Three-level `max_ranges` resolution (location → server →
    /// http; default [DEFAULT_MAX_RANGES] — mirrors the
    /// NGX_MAX_INT32_VALUE merge default).
    pub fn effective_max_ranges(&self, server: &ServerConfig, loc: Option<&LocationConfig>) -> u64 {
        loc.and_then(|l| l.max_ranges)
            .or(server.max_ranges)
            .unwrap_or(self.max_ranges)
    }

    /// Three-level retry-policy resolution (location → server →
    /// http; defaults: error|timeout flags, unlimited tries/timeout
    /// — mirrors ngx_http_upstream_module).
    pub fn effective_next_upstream(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> NextUpstreamPolicy {
        NextUpstreamPolicy {
            flags: loc
                .and_then(|l| l.next_upstream)
                .or(server.next_upstream)
                .unwrap_or(self.next_upstream),
            tries: loc
                .and_then(|l| l.next_upstream_tries)
                .or(server.next_upstream_tries)
                .or(self.next_upstream_tries_some())
                .unwrap_or(0),
            timeout: loc
                .and_then(|l| l.next_upstream_timeout)
                .or(server.next_upstream_timeout)
                .or(self.next_upstream_timeout_some())
                .unwrap_or(Duration::ZERO),
        }
    }

    fn next_upstream_tries_some(&self) -> Option<u32> {
        (self.next_upstream_tries != 0).then_some(self.next_upstream_tries)
    }

    fn next_upstream_timeout_some(&self) -> Option<Duration> {
        (self.next_upstream_timeout != Duration::ZERO).then_some(self.next_upstream_timeout)
    }

    /// Three-level `keepalive_timeout` resolution (ngx_conf_merge:
    /// location → server → http). `None` at every level → default
    /// **75s** (mirrors nginx's NGX_HTTP_KEEPALIVE_TIMEOUT
    /// default).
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

    /// Three-level `client_header_timeout` resolution (ngx_conf_merge:
    /// location → server → http). `None` at every level → default
    /// **60s** (mirrors the ngx_http_core_module.c:3497 merge
    /// default).
    pub fn effective_client_header_timeout(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Duration {
        loc.and_then(|l| l.client_header_timeout)
            .or(server.client_header_timeout)
            .or(self.client_header_timeout)
            .unwrap_or(DEFAULT_CLIENT_HEADER_TIMEOUT)
    }

    /// Three-level `proxy_intercept_errors` resolution (location →
    /// server → http). `None` at every level → default **off** (the
    /// ngx_http_proxy_module.c:3943-3944 merge default — real upstream
    /// error bodies pass through).
    pub fn effective_proxy_intercept_errors(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> bool {
        loc.and_then(|l| l.proxy_intercept_errors)
            .or(server.proxy_intercept_errors)
            .or(self.proxy_intercept_errors)
            .unwrap_or(false)
    }

    /// Three-level sendfile resolution (location → server → http →
    /// default off — mirrors ngx_http_core_module's merge semantics;
    /// nginx defaults to off).
    pub fn effective_sendfile(&self, server: &ServerConfig, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.sendfile)
            .or(server.sendfile)
            .or(self.sendfile)
            .unwrap_or(false)
    }
}

impl HttpConfig {
    /// Server selection (default server = servers[0] — single-listener
    /// semantics).
    pub fn find_server(&self, host: Option<&str>) -> &ServerConfig {
        self.find_server_for(host, 0)
    }

    /// Server selection (mirrors ngx_http_find_virtual_server +
    /// ngx_hash_find_combined + ngx_http_core_server_name).
    /// Unscoped variant (scans all servers — single-listener semantics;
    /// production routing scopes to the accepting listener's group via
    /// [`Self::find_server_in_group`]).
    /// Priority: exact (case-insensitive) → leading wildcard
    /// `*.suffix` (the suffix itself and subdomains) → trailing
    /// wildcard `prefix.*` (at least one subdomain label) → regex
    /// `~pat` (declaration order) → default server (`default_idx` —
    /// for multiple listeners, the `default_server`-flagged server
    /// of that address when present, else the first server declared
    /// for it — mirroring ngx_http.c's per-addr default_server).
    pub fn find_server_for(&self, host: Option<&str>, default_idx: usize) -> &ServerConfig {
        let default_idx = default_idx.min(self.servers.len() - 1);
        let Some(h) = host else {
            return &self.servers[default_idx];
        };
        // port-stripped matching host (cf. ngx_http_validate_host —
        // "name:port" matches server_name "name"; the stored header
        // value stays raw, cf. $http_host)
        let h = strip_host_port(h);
        if h.is_empty() {
            return &self.servers[default_idx];
        }
        // 1-3. exact/wildcard (cf. the ngx_hash_find_combined order + wc_head/
        // wc_tail semantics — longest suffix/prefix wins, see match_wildcard_names;
        // zero-allocation ASCII case-insensitive direct comparison)
        if let Some(i) = match_wildcard_names(self.servers.iter().map(|s| &s.server_name[..]), h) {
            return &self.servers[i];
        }
        // 4. regex server_name (`~pat`; nginx declaration order — this project approximates by
        // flattening in server declaration order. Casing: pattern contains uppercase → caseless, cf.
        // the NGX_REGEX_CASELESS decision of ngx_http_core_server_name).
        // The lowercase host copy is built here only (cold path — regex
        // server_names are rare; the hot exact/wildcard path stays zero-alloc)
        let hl = h.to_lowercase();
        for s in &self.servers {
            for n in &s.server_name {
                let Some(pat) = n.strip_prefix('~') else {
                    continue;
                };
                if let Some(re) = server_name_regex(pat) {
                    if re.is_match(&hl) {
                        return s;
                    }
                }
            }
        }
        // 5. default server (per-listener: default_idx)
        &self.servers[default_idx]
    }

    /// Listener-scoped server selection (mirrors the nginx per-addr_conf
    /// virtual_names scoping — ngx_http_find_virtual_server and
    /// ngx_http_ssl_servername search `hc->addr_conf->virtual_names`, so
    /// another listener's server_name can never capture this connection).
    /// `group` holds the global server indices sharing the connection's
    /// listener; `default_idx` is the fallback (a global index — the
    /// listener's default server). Same priority as find_server_for:
    /// exact → leading wildcard → trailing wildcard → regex (declaration
    /// order) → default.
    pub fn find_server_in_group(
        &self,
        group: &[usize],
        host: Option<&str>,
        default_idx: usize,
    ) -> &ServerConfig {
        let default_idx = default_idx.min(self.servers.len() - 1);
        let Some(raw) = host else {
            return &self.servers[default_idx];
        };
        // port-stripped matching host (cf. ngx_http_validate_host)
        let h = strip_host_port(raw);
        if h.is_empty() {
            return &self.servers[default_idx];
        }
        // 1-3. exact/wildcard within the group (match indices are relative
        // to the group iteration — remapped to global server indices)
        if let Some(rel) =
            match_wildcard_names(group.iter().map(|&i| &self.servers[i].server_name[..]), h)
        {
            return &self.servers[group[rel]];
        }
        // 4. regex server_name within the group (declaration order — the
        // lowercase copy is built only here, cold path, as find_server_for)
        let hl = h.to_lowercase();
        for &i in group {
            for n in &self.servers[i].server_name {
                let Some(pat) = n.strip_prefix('~') else {
                    continue;
                };
                if let Some(re) = server_name_regex(pat) {
                    if re.is_match(&hl) {
                        return &self.servers[i];
                    }
                }
            }
        }
        // 5. default server (per-listener: default_idx)
        &self.servers[default_idx]
    }

    /// Upstream group lookup (a proxy_pass host matching a group
    /// name; mirrors ngx_http_upstream_get_by_name — deviation:
    /// case-sensitive exact matching, nginx is case-insensitive).
    pub fn find_upstream(&self, name: &str) -> Option<usize> {
        self.upstreams.iter().position(|u| u.name == name)
    }

    /// Location selection (mirrors ngx_http_core_find_location +
    /// find_static_location semantics):
    /// exact (`=`) wins immediately > `^~` longest prefix (skips
    /// regex — mirrors noregex) > first regex hit in declaration
    /// order > longest prefix. Returns `None` when no location is
    /// configured → the http layer uses the server default.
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
                    // regex evaluated later (prefix/exact first)
                }
                LocationKind::Named => {
                    // named locations never participate in URI matching (cf.
                    // ngx_http_named_location is only reached via internal redirect)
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

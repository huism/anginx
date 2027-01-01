//! Config error type and its display.
//!
//! Mirrors nginx's config-error paths: parse-time failures abort with
//! the directive context attached (`ngx_conf_log_error` EMERG/ALERT in
//! `src/core/ngx_conf_file.c`).

use std::fmt;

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
    /// Unknown directive (mirrors nginx EMERG "unknown directive
    /// \"%V\", in %V" — removing a module makes its directives
    /// unknown: a direct consequence of registry dispatch)
    UnknownDirective(String),
    /// Invalid server_name (mirrors the ngx_http_core_server_name
    /// EMERG "server name \"%V\" is invalid")
    ServerNameInvalid(String),
    /// Invalid `if_modified_since` value (mirrors ngx_conf_set_enum_slot
    /// rejecting values outside off/exact/before)
    ImsModeInvalid(String),
    /// Invalid `resolver` parameter (mirrors ngx_resolver.c EMERG
    /// "invalid parameter: %V" for bad ipv4=/ipv6= values, plus the
    /// `"ipv4" and "ipv6" cannot both be "off"` check)
    ResolverInvalidParam(String),
    /// Invalid `resolver` address argument (mirrors the
    /// `%s in resolver "%V"` EMERG on ngx_parse_url failure —
    /// nginx accepts IP literals only)
    ResolverAddressInvalid(String),
    /// Duplicate `resolver` directive at one level (mirrors
    /// ngx_http_core_resolver's "is duplicate" return)
    ResolverDuplicate,
    /// Invalid `max_ranges` argument (mirrors ngx_conf_set_num_slot
    /// EMERG "the argument \"%V\" must be a number")
    MaxRangesInvalid(String),
    /// Duplicate `default_server` flag for one address:port
    /// (mirrors ngx_http.c:1305-1317 EMERG "a duplicate default
    /// server for %V")
    DuplicateDefaultServer(String),
    /// Invalid `log_format` definition (unknown variable / bad
    /// escape value / duplicate format name)
    LogFormatInvalid(String),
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
            ConfigError::ImsModeInvalid(s) => {
                write!(
                    f,
                    "invalid value \"{}\" (if_modified_since), must be \"off\", \"exact\" or \"before\"",
                    s
                )
            }
            ConfigError::ResolverInvalidParam(s) => {
                write!(f, "invalid parameter: {} (resolver)", s)
            }
            ConfigError::ResolverAddressInvalid(s) => {
                write!(f, "invalid address in resolver \"{}\"", s)
            }
            ConfigError::ResolverDuplicate => {
                write!(f, "\"resolver\" directive is duplicate")
            }
            ConfigError::MaxRangesInvalid(s) => {
                write!(f, "the argument \"{}\" must be a number (max_ranges)", s)
            }
            ConfigError::DuplicateDefaultServer(a) => {
                write!(f, "a duplicate default server for {}", a)
            }
            ConfigError::LogFormatInvalid(s) => write!(f, "invalid log format: {}", s),
        }
    }
}

impl std::error::Error for ConfigError {}

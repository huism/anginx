//! TLS module: `listen ... ssl` and the certificate/key directives.
//!
//! cf. `ngx_http_ssl_module.c`.

use super::{CmdContext, CommandDef, HttpModule, ModuleRegistry, ScopeMut};
use crate::config::{self, ConfigError};
use ngx_conf::Directive;
use std::path::PathBuf;

// ---------------------------------------------------------------------------
// ssl (cf. ngx_http_ssl_module.c)
// ---------------------------------------------------------------------------

/// TLS module: certificate directives (the `ssl` flag on `listen` is
/// parsed by the core `listen` directive — mirrors how nginx's listen
/// handler cooperates with the ssl module).
pub struct SslModule;

const SSL_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "ssl_certificate",
        contexts: &[CmdContext::Server],
    },
    CommandDef {
        name: "ssl_certificate_key",
        contexts: &[CmdContext::Server],
    },
];

impl HttpModule for SslModule {
    fn name(&self) -> &'static str {
        "ssl"
    }
    fn commands(&self) -> &'static [CommandDef] {
        SSL_COMMANDS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        let s = scope.server.as_mut().expect("ssl 指令仅 server 上下文");
        match d.name.as_str() {
            "ssl_certificate" => {
                *s.ssl_certificate = Some(PathBuf::from(config::first_arg(d, "ssl_certificate")?));
            }
            "ssl_certificate_key" => {
                *s.ssl_certificate_key =
                    Some(PathBuf::from(config::first_arg(d, "ssl_certificate_key")?));
            }
            other => {
                return Err(ConfigError::LocationInvalid(format!(
                    "ssl: unhandled directive '{}'",
                    other
                )))
            }
        }
        Ok(())
    }
}

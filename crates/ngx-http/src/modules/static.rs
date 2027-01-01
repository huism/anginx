//! Static-file fallback content handler.
//!
//! cf. `ngx_http_static_module.c`.

use super::{
    static_request_of, HttpModule, ModuleRegistry, Phase, PhaseCtx, PhaseHandlers, PhaseOutcome,
    ScopeMut,
};
use crate::config::{ConfigError, LocationKind};
use ngx_conf::Directive;

// ---------------------------------------------------------------------------
// static (cf. ngx_http_static_module.c)
// ---------------------------------------------------------------------------

/// Static-file module: the CONTENT-phase fallback handler (root/alias
/// dual-path mapping; conditional requests, Range and autoindex are
/// handled inside `static_mod`).
pub struct StaticModule;

impl HttpModule for StaticModule {
    fn name(&self) -> &'static str {
        "static"
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::Content, static_content_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        _d: &Directive,
        _scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        Ok(()) // no directives (root/index/etag/autoindex/alias belong to core)
    }
}

/// CONTENT handler (cf. ngx_http_static_handler).
fn static_content_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let sreq = static_request_of(ctx, ctx.req.line.version);
    let resp = match ctx.loc {
        Some(l) if l.alias.is_some() => {
            let alias = l.alias.as_ref().expect("已判 is_some");
            // regex location: $1..$9 capture expansion (cf. ngx_http_sub_
            // variables); prefix location: prefix-strip concatenation
            let fs = if matches!(
                l.kind,
                LocationKind::Regex | LocationKind::RegexCaseInsensitive
            ) {
                crate::static_mod::expand_alias_captures(alias, l.regex.as_ref(), ctx.normalized)
            } else {
                crate::static_mod::map_alias_path(alias, ctx.normalized, l.prefix.len())
            };
            crate::static_mod::serve_path(&fs, ctx.normalized, ctx.index, &sreq)
        }
        _ => crate::static_mod::serve_file(ctx.root, ctx.index, ctx.normalized, &sreq),
    };
    PhaseOutcome::Response(resp)
}

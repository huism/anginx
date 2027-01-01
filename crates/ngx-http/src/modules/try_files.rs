//! `try_files` directive and the fallback handler.
//!
//! cf. the core-module try_files handling in `ngx_http_core_module.c`.

use super::{
    static_request_of, CmdContext, CommandDef, HttpModule, ModuleRegistry, Phase, PhaseCtx,
    PhaseHandlers, PhaseOutcome, ScopeMut,
};
use crate::config::{parse_try_files, ConfigError, LocationKind};
use crate::response::{error_page, HttpResponse};
use ngx_conf::Directive;

// ---------------------------------------------------------------------------
// try_files (cf. ngx_http_try_files_module.c)
// ---------------------------------------------------------------------------

/// try_files module: a PREACCESS-phase handler (mirrors
/// `ngx_http_try_files_module`, registered in
/// `NGX_HTTP_PREACCESS_PHASE`).
pub struct TryFilesModule;

const TRY_FILES_COMMANDS: &[CommandDef] = &[CommandDef {
    name: "try_files",
    contexts: &[CmdContext::Location],
}];

impl HttpModule for TryFilesModule {
    fn name(&self) -> &'static str {
        "try_files"
    }
    fn commands(&self) -> &'static [CommandDef] {
        TRY_FILES_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::PreAccess, try_files_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        let l = scope
            .location
            .as_mut()
            .expect("try_files 仅 location 上下文");
        *l.try_files = Some(parse_try_files(d)?);
        Ok(())
    }
}

/// PREACCESS handler (ported from ngx_http_try_files_handler):
/// probes in order (the last item is not probed: `=CODE` → error
/// response; `/uri` → internal-redirect fallback; `@name` is not
/// supported — warn then pass through); a `$uri` hit → Next (the
/// normal flow serves the same file); other hits / `$uri/` → serve
/// that path directly.
fn try_files_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let Some(loc) = ctx.loc else {
        return PhaseOutcome::Next;
    };
    let Some(tf) = loc.try_files.as_ref() else {
        return PhaseOutcome::Next;
    };
    let version = ctx.req.line.version;
    let sreq = static_request_of(ctx, version);

    let last_idx = tf.len().saturating_sub(1);
    for (i, item) in tf.iter().enumerate() {
        let last = i == last_idx;

        // last-argument special case (cf. the handler fallback branch: never stat)
        if last {
            if let Some(code) = item.strip_prefix('=') {
                // numeric form validated at config time
                let status: u16 = code.parse().unwrap_or(500);
                return PhaseOutcome::Response(error_page(version, status, ctx.keep_alive));
            }
            if let Some(name) = item.strip_prefix('@') {
                // named-location fallback (cf. ngx_http_named_location:
                // keep the original URI and switch to loc_conf static serving). Deviation: no
                // uri_changes loop protection (single delivery)
                let nloc = ctx
                    .server
                    .locations
                    .iter()
                    .find(|l| matches!(l.kind, LocationKind::Named) && l.prefix == name);
                return match nloc {
                    Some(l) => {
                        let root = ctx.server.effective_root(Some(l));
                        let index = ctx.server.effective_index(Some(l));
                        let mut sreq_n = static_request_of(ctx, version);
                        sreq_n.autoindex = ctx.server.effective_autoindex(Some(l));
                        sreq_n.etag_enabled = ctx.server.effective_etag(Some(l));
                        PhaseOutcome::Response(crate::static_mod::serve_file(
                            root,
                            index,
                            ctx.normalized,
                            &sreq_n,
                        ))
                    }
                    None => {
                        // named location not found → 500 (cf.
                        // ngx_http_named_location "could not find")
                        ngx_core::ngx_warn!("try_files: named location '{}' not found", item);
                        PhaseOutcome::Response(error_page(version, 500, ctx.keep_alive))
                    }
                };
            }
            if item.starts_with('/') {
                return PhaseOutcome::Response(try_files_fallback(
                    item, ctx.root, ctx.index, &sreq,
                ));
            }
            // trailing $uri/$uri/ form: falls through to the stat below (cf. nginx also stats)
        }

        // stat target determination
        let (cand_uri, test_dir) = match item.as_str() {
            "$uri" => (ctx.normalized.to_vec(), false),
            "$uri/" => {
                let mut v = ctx.normalized.to_vec();
                // do not append a duplicate trailing slash (cf. the merge_slashes semantics,
                // avoiding "//" mapping escape)
                if !v.ends_with(b"/") {
                    v.push(b'/');
                }
                (v, true)
            }
            other => {
                // literal relative path (form validated at config time): trailing slash → directory test
                let test_dir = other.ends_with('/');
                let mut v: Vec<u8> = Vec::new();
                if !other.starts_with('/') {
                    v.push(b'/');
                }
                let trimmed = if test_dir {
                    &other[..other.len() - 1]
                } else {
                    other
                };
                v.extend_from_slice(trimmed.as_bytes());
                (v, test_dir)
            }
        };

        let cand = match super::map_uri_path(Some(loc), ctx.root, &cand_uri) {
            Some(p) => p,
            None => continue, // mapping refused (.. defense) → treated as a miss
        };
        let hit = if test_dir {
            cand.is_dir()
        } else {
            cand.is_file()
        };
        if !hit {
            continue;
        }

        // hit: cf. the handler r->uri setting + NGX_DECLINED following phases
        return match item.as_str() {
            "$uri" => PhaseOutcome::Next, // uri unchanged → normal flow serves the same file
            _ => PhaseOutcome::Response(crate::static_mod::serve_path(
                &cand, &cand_uri, ctx.index, &sreq,
            )),
        };
    }
    PhaseOutcome::Next
}

/// try_files last-item `/uri` fallback: internal redirect (cf.
/// ngx_http_internal_redirect; simplification: served directly
/// under the current root, no location re-matching, no try_files
/// recursion).
fn try_files_fallback(
    target: &str,
    root: &std::path::Path,
    index: &[String],
    sreq: &crate::static_mod::StaticRequest<'_>,
) -> HttpResponse {
    // ?args split (cf. split_args; static serving does not consume args)
    let path_part = target.split('?').next().unwrap_or(target);
    let flags = crate::parse::UriFlags {
        complex: path_part.contains('.') || path_part.contains('#'),
        quoted: path_part.contains('%'),
        plus: path_part.contains('+'),
    };
    match crate::uri::normalize(path_part.as_bytes(), flags) {
        Ok(normalized) => crate::static_mod::serve_file(root, index, &normalized, sreq),
        Err(_) => error_page(sreq.version, 404, sreq.keep_alive),
    }
}

//! Concat module: the `concat` directive delivering merged files
//! (project-specific; no direct nginx counterpart module).

use super::{
    CmdContext, CommandDef, HttpModule, ModuleRegistry, Phase, PhaseCtx, PhaseHandlers,
    PhaseOutcome, ScopeMut,
};
use crate::config::{self, ConfigError};
use crate::response::{error_page, HttpResponse};
use ngx_conf::Directive;

// ---------------------------------------------------------------------------
// concat (cf. ngx_http_concat_module.c)
// ---------------------------------------------------------------------------

/// Concat module: a CONTENT-phase handler (mirrors
/// `ngx_http_concat_module`, registered in `NGX_HTTP_CONTENT_PHASE`).
/// Deviation: nginx merges file outputs via a subrequest chain; this
/// project materializes the merge (synchronous reads concatenated
/// into a single body — streaming chunked output is deferred).
pub struct ConcatModule;

const CONCAT_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "concat",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "concat_files",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "concat_unique",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "concat_delimiter",
        contexts: &[CmdContext::Location],
    },
];

impl HttpModule for ConcatModule {
    fn name(&self) -> &'static str {
        "concat"
    }
    fn commands(&self) -> &'static [CommandDef] {
        CONCAT_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::Content, concat_handler)],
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
        let l = scope.location.as_mut().expect("concat 仅 location 上下文");
        config::apply_concat_directive(d, l.concat_over)?;
        Ok(())
    }
}

/// CONTENT handler (ported from ngx_http_concat_handler): reads and
/// concatenates files per the concat_files list (unique dedup — cf.
/// concat_unique default on; separator concat_delimiter — cf.
/// default empty); any missing file → 404 (cf. a failed subrequest
/// failing the whole). Content-Type comes from the first file,
/// Last-Modified from the latest mtime; no ETag is generated
/// (deviation — nginx generates one per subrequest, the merged
/// output has no unified ETag semantics).
fn concat_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let Some(loc) = ctx.loc else {
        return PhaseOutcome::Next;
    };
    let ov = loc.concat.effective();
    if !ov.enabled || ov.files.is_empty() {
        return PhaseOutcome::Next;
    }
    let version = ctx.req.line.version;
    let mut body: Vec<u8> = Vec::new();
    let mut first = true;
    let mut ctype: Option<&'static str> = None;
    let mut last_modified: u64 = 0;
    let mut seen: Vec<&str> = Vec::new();
    for f in &ov.files {
        // unique dedup (cf. concat_unique: the same path is merged only once)
        if ov.unique && seen.contains(&f.as_str()) {
            continue;
        }
        seen.push(f);
        // root-relative (cf. the nginx root+file literal concatenation — a leading `/`
        // is a path inside root, not a filesystem-absolute path; Path::join would replace the whole path)
        let path = ctx.root.join(f.trim_start_matches('/'));
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(_) => {
                // cf. subrequest failure → whole-request 404 (error_page postprocessing participates)
                return PhaseOutcome::Response(error_page(version, 404, ctx.keep_alive));
            }
        };
        if ctype.is_none() {
            ctype = Some(crate::static_mod::content_type(&path));
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            if let Ok(t) = meta.modified() {
                let secs = t
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                last_modified = last_modified.max(secs);
            }
        }
        // delimiter (cf. delimiter: inserted between files — not before the first)
        if !first {
            body.extend_from_slice(ov.delimiter.as_bytes());
        }
        first = false;
        body.extend_from_slice(&data);
    }
    let mut resp = HttpResponse::new(version, 200);
    resp.keep_alive = ctx.keep_alive;
    if let Some(ct) = ctype {
        resp.headers.push(("Content-Type".into(), ct.to_string()));
    }
    if last_modified > 0 {
        resp.headers.push((
            "Last-Modified".into(),
            crate::response::format_http_date(last_modified),
        ));
    }
    resp.body = body;
    PhaseOutcome::Response(resp)
}

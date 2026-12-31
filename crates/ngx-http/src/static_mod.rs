//! # Static file serving
//!
//! (extensions: conditional requests / Range / directory redirect
//! / autoindex.)
//!
//! Mirrors nginx:
//!
//! - Main handler: `src/http/modules/ngx_http_static_module.c`
//!   (last_modified_time always set, etag per directive, POST → 405,
//!   allow_ranges = 1, directory without trailing slash → 301)
//! - Conditional requests:
//!   `src/http/modules/ngx_http_not_modified_filter_module.c`
//!   (If-Unmodified-Since/If-Match → 412; If-Modified-Since/
//!   If-None-Match → 304; 304 clears Content-Type/Content-Length)
//! - Range: `src/http/modules/ngx_http_range_filter_module.c`
//!   (parsing rules line up with ngx_http_range_parse;
//!   206/416/Accept-Ranges)
//! - URI → path: `ngx_http_map_uri_to_path`
//!   (src/http/ngx_http_request.c)
//! - autoindex: `ngx_http_autoindex_module.c` (simplified list
//!   format)
//!
//! # Simplification decisions
//!
//! - **File delivery split by size**: bodies up to the http layer's
//!   synchronous bound are read inline during the request cycle (cf.
//!   the nginx sendfile-off handler doing IO in the handler context);
//!   larger bodies stream through io_uring async chunked reads so the
//!   event loop never blocks on them
//! - Range multi-interval multipart/byteranges implemented (boundary
//!   segmentation + per-part Content-Type/Content-Range) with the
//!   `max_ranges` limit (0 disables range processing; over-limit
//!   multi-range → full 200 — ngx_http_range_filter_module.c
//!   166/387); deviations: body materialized (synchronous interval
//!   reads) instead of an in-file segment chain; the `If-Range`
//!   header is not handled
//! - IMS comparison modes follow the `if_modified_since` directive
//!   (off/exact/before; nginx 1.27.4 default exact)
//!   (directive support left for later)
//! - autoindex lists are simplified HTML (nginx's table/Mtime/Size
//!   columns left for later)
//! - The 301 Location uses the normalized path + "/" (nginx escapes
//!   the original uri; args are attached, escaping left for later)
//!
//! ```
//! use std::path::Path;
//! use ngx_http::static_mod::{content_type, map_uri_to_path};
//!
//! assert_eq!(content_type(Path::new("a.css")), "text/css");
//! assert_eq!(content_type(Path::new("noext")), "application/octet-stream");
//!
//! // Traversal defense: .. segments are rejected
//! assert!(map_uri_to_path(Path::new("/srv/www"), b"/../etc/passwd").is_none());
//! assert_eq!(map_uri_to_path(Path::new("/srv/www"), b"/a/b.txt"),
//!            Some(std::path::PathBuf::from("/srv/www/a/b.txt")));
//! ```

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::http_date::parse_http_time;
use crate::parse::{HttpVersion, Method};
use crate::response::{error_page, format_http_date, HttpResponse, StreamedFile};

/// Request context for serving (assembled by the http layer from
/// ParsedRequest + configuration).
pub struct StaticRequest<'a> {
    pub method: Method,
    pub version: HttpVersion,
    pub keep_alive: bool,
    /// The `etag` directive (mirrors clcf->etag, default off)
    pub etag_enabled: bool,
    /// The `autoindex` directive (mirrors clcf->autoindex, default
    /// off)
    pub autoindex: bool,
    /// `if_modified_since` comparison mode (mirrors
    /// clcf->if_modified_since; nginx 1.27.4 default Exact)
    pub ims_mode: crate::config::ImsMode,
    /// The `max_ranges` directive (mirrors clcf->max_ranges;
    /// 0 = range processing disabled; over-limit multi-range →
    /// full 200 — ngx_http_range_filter_module.c:166/387)
    pub max_ranges: u64,
    /// Query string (for 301 Location concatenation)
    pub args: Option<&'a [u8]>,
    /// Raw Range header value
    pub range: Option<&'a [u8]>,
    pub if_modified_since: Option<&'a [u8]>,
    pub if_none_match: Option<&'a [u8]>,
    pub if_match: Option<&'a [u8]>,
    pub if_unmodified_since: Option<&'a [u8]>,
}

/// Content-Type inference (a common subset of vendor conf/mime.types
/// plus `default_type application/octet-stream`).
pub fn content_type(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "html" | "htm" | "shtml" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "css" => "text/css",
        "js" => "application/javascript",
        "json" => "application/json",
        "txt" => "text/plain",
        "png" => "image/png",
        "jpeg" | "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" | "svgz" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff" | "woff2" => "font/woff",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// URI path → filesystem path (mirrors `ngx_http_map_uri_to_path`).
///
/// Input must be the **normalized** uri path segment (the
/// `crate::uri::normalize` product, `..` already folded); defense in
/// depth: any remaining `..` segment is rejected (`None`).
pub fn map_uri_to_path(root: &Path, uri_path: &[u8]) -> Option<PathBuf> {
    // defense in depth: reject .. segments (normally already folded by normalize)
    if uri_path.split(|&b| b == b'/').any(|seg| seg == b"..") {
        return None;
    }
    let rel_bytes = uri_path.strip_prefix(b"/").unwrap_or(uri_path);
    if rel_bytes.is_empty() {
        return Some(root.to_path_buf());
    }
    let rel = std::ffi::OsStr::from_bytes(rel_bytes);
    Some(root.join(rel))
}

/// Main static-serving entry point (streamed file mode): returns an
/// HttpResponse — 200/206 carry a [`StreamedFile`] (empty body,
/// explicit CL; http_server delivers small bodies inline during the
/// request cycle and larger ones in io_uring async chunks), other
/// statuses (301/304/403/404/412/416) are complete responses. HEAD
/// body clearing is handled uniformly by the http layer.
pub fn serve_file(
    root: &Path,
    index: &[String],
    uri_path: &[u8],
    req: &StaticRequest,
) -> HttpResponse {
    match map_uri_to_path(root, uri_path) {
        Some(p) => serve_path(&p, uri_path, index, req),
        None => error_page(req.version, 403, req.keep_alive),
    }
}

/// Fully-buffered static serving (synchronous-read fallback path:
/// test assertions / consumers needing the whole body; streaming
/// serving uses [`serve_file`]).
pub fn serve(root: &Path, index: &[String], uri_path: &[u8], req: &StaticRequest) -> HttpResponse {
    materialize(serve_file(root, index, uri_path, req))
}

/// Materialize a streamed response into a full body (synchronous
/// read of `[offset, offset+len)`; read failure → 404 — mirroring the
/// old synchronous-read semantics).
///
/// Streaming gzip flag (`gzip_level` set — cf. the postprocess gzip
/// branch): the materialized body is compressed here. The HTTP/1
/// streaming path feeds the file read loop into the gzip encoder
/// instead; a materializing consumer (the h2 frame construction)
/// sends the body as-is — without the compression the response would
/// carry raw bytes under an already-announced `Content-Encoding:
/// gzip` (browser inflate failure → blank page).
pub fn materialize(resp: HttpResponse) -> HttpResponse {
    let mut resp = resp;
    // taken, not cloned: the open handle (if carried) rides into the
    // read below — the clone would drop it and re-open by path
    let f = match resp.file.take() {
        Some(f) => f,
        None => return resp,
    };
    let read = match f.fh.as_ref() {
        Some(fh) => read_at_all(fh, f.offset, f.len),
        None => read_range(&f.path, f.offset, f.len),
    };
    match read {
        Ok(data) => {
            resp.body = match f.gzip_level {
                Some(level) => match crate::gzip::compress(&data, level) {
                    Ok(c) => c,
                    // compression failure is unreachable in practice
                    // (Vec sink) — keep the raw body but drop the
                    // encoding claims so the response stays consistent
                    Err(_) => {
                        resp.headers.retain(|(n, _)| {
                            !n.eq_ignore_ascii_case("content-encoding")
                                && !n.eq_ignore_ascii_case("vary")
                        });
                        data
                    }
                },
                None => data,
            };
        }
        Err(_) => return error_page(resp.version, 404, resp.keep_alive),
    }
    resp
}

/// Range read (shared by materialization and the gzip fallback).
///
/// ```
/// use std::path::Path;
/// use ngx_http::static_mod::read_range;
///
/// // Missing file → Err (callers fold into 404)
/// assert!(read_range(Path::new("/nonexistent-file"), 0, 1).is_err());
/// ```
pub fn read_range(path: &Path, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let fh = std::fs::File::open(path)?;
    read_at_all(&fh, offset, len)
}

/// Reads `[offset, offset+len)` through an open handle (the
/// open-first carrier of the handler context — cf.
/// ngx_http_static_handler reading through the ngx_open_cached_file
/// result). pread at the offset (consolidates the former lseek+read
/// pair into one syscall — cf. the ngx_open_cached_file +
/// ngx_read_file single-fd model); short reads are looped to preserve
/// the read_exact semantics (EOF before len → UnexpectedEof).
pub fn read_at_all(fh: &std::fs::File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; len as usize];
    let mut done = 0usize;
    while done < buf.len() {
        let n = fh.read_at(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        done += n;
    }
    Ok(buf)
}

/// alias path mapping (per the `uri[alias..]` splicing of
/// ngx_http_map_uri_to_path): strip the location prefix length from
/// the uri, then append to the alias path.
///
/// Convention: both the alias and the location prefix end with
/// `/` (a lenient subset of the nginx config-time check).
pub fn map_alias_path(alias: &Path, uri_path: &[u8], prefix_len: usize) -> PathBuf {
    let rest = uri_path.get(prefix_len..).unwrap_or(b"");
    alias.join(std::ffi::OsStr::from_bytes(rest))
}

/// alias capture expansion for regex locations (per the `$1..$9`
/// substitution of ngx_http_sub_variables + ngx_http_named_location
/// semantics: under a regex location the alias is the whole
/// expansion result, with no prefix stripping).
///
/// Supported forms: `$N` / `$NN` (consecutive digits — `$12` means
/// capture 12, not `$1` + "2", mirroring nginx's multi-digit
/// parsing) and `${N}` / `${NN}` (brace form for disambiguation,
/// e.g. `${1}x` vs `$1x`). An unmatched/missing capture expands to
/// the empty string. Alphabetic names (`${host}` etc.) are kept
/// literally (a variable-resolution layer is left for later).
///
/// ```
/// use std::path::PathBuf;
/// use ngx_http::static_mod::expand_alias_captures;
/// use ngx_http::config::CompiledRegex;
///
/// let re = CompiledRegex::new(r"/avatar/(\d+)", false).unwrap();
/// let out = expand_alias_captures(
///     &PathBuf::from("/srv/img/$1.png"),
///     Some(&re),
///     b"/avatar/42",
/// );
/// assert_eq!(out, PathBuf::from("/srv/img/42.png"));
/// ```
pub fn expand_alias_captures(
    alias: &Path,
    regex: Option<&crate::config::CompiledRegex>,
    uri_path: &[u8],
) -> PathBuf {
    let Some(re) = regex else {
        // defense: a regex location must have a compiled regex — missing falls back to the alias itself
        return alias.to_path_buf();
    };
    let uri = String::from_utf8_lossy(uri_path).into_owned();
    let caps = re.captures(&uri);
    let src = alias.to_string_lossy().into_owned();
    let mut out = String::with_capacity(src.len());
    let bytes: Vec<char> = src.chars().collect();
    let mut i = 0;
    // capture replacement (captures Vec index N-1 ↔ $N):
    // → `$N`/`$NN` consecutive-digit form (cf. the nginx multi-digit parse `$10`)
    // → `${N}`/`${NN}` brace form (multi-character disambiguation: `${1}x` vs `$1x`)
    // → `${name}` alphabetic-name form unsupported (variable resolution layer deferred — kept literal)
    while i < bytes.len() {
        if bytes[i] == '$' && i + 1 < bytes.len() {
            if bytes[i + 1] == '{' {
                if let Some(close) = bytes[i + 2..].iter().position(|&c| c == '}') {
                    let name: String = bytes[i + 2..i + 2 + close].iter().collect();
                    if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
                        let n: usize = name.parse().unwrap_or(0);
                        if n >= 1 {
                            if let Some(cs) = &caps {
                                if let Some(Some(m)) = cs.get(n - 1) {
                                    out.push_str(m);
                                }
                            }
                        }
                        i += close + 3; // ${ + name + }
                        continue;
                    }
                }
                // illegal/alphabetic name → kept literal (`$` advances one character)
                out.push(bytes[i]);
                i += 1;
                continue;
            }
            if bytes[i + 1].is_ascii_digit() {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let name: String = bytes[i + 1..j].iter().collect();
                let n: usize = name.parse().unwrap_or(0);
                if n >= 1 {
                    if let Some(cs) = &caps {
                        if let Some(Some(m)) = cs.get(n - 1) {
                            out.push_str(m);
                        }
                    }
                }
                i = j;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(out)
}

/// The attribute set the static branches consume (cf. the
/// S_ISDIR/S_ISREG type checks, of.size and of.mtime of
/// ngx_http_static_handler): (is_dir, is_file, size, mtime seconds).
type FileAttrs = (bool, bool, u64, u64);

/// fstat on an open handle (cf. the ngx_open_cached_file model — the
/// handler stats the file it opened; a plain `fstat` is the cheapest
/// equivalent, where std's `File::metadata` goes through
/// statx(AT_EMPTY_PATH)).
fn fstat_attrs(fh: &std::fs::File) -> Option<FileAttrs> {
    use std::os::unix::io::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(AsRawFd::as_raw_fd(fh), &mut st) } != 0 {
        return None;
    }
    let t = st.st_mode & libc::S_IFMT;
    Some((
        t == libc::S_IFDIR,
        t == libc::S_IFREG,
        st.st_size as u64,
        u64::try_from(st.st_mtime).unwrap_or(0),
    ))
}

/// Path stat probe (the cold fallback — a failing open keeps the
/// former stat-based branch structure, e.g. an unreadable directory
/// still reaches the directory branch).
fn path_attrs(p: &Path) -> Option<FileAttrs> {
    let m = std::fs::metadata(p).ok()?;
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((m.is_dir(), m.is_file(), m.len(), mtime))
}

/// Path → response main flow (shared by root/alias; mirrors the part
/// of ngx_http_static_handler after mapping: directory branch →
/// metadata → conditional requests → Range → file read).
pub fn serve_path(
    fs_path: &Path,
    uri_path: &[u8],
    index: &[String],
    req: &StaticRequest,
) -> HttpResponse {
    let path = fs_path.to_path_buf();

    // open-first file access (cf. ngx_http_static_handler:
    // ngx_open_cached_file opens the file and the fstat on the open
    // handle supplies type/size/mtime — one path walk per request; the
    // former stat probe walked the path again on the send-side open).
    // The open handle rides the response (`StreamedFile.fh`) so the
    // byte consumers read through it instead of re-opening. O_NONBLOCK
    // keeps the open non-blocking for FIFOs (the former stat probe
    // never blocked; a plain open on a FIFO would wait for a writer) —
    // the flag is inert for regular files, directories and sockets. A
    // failing open (or fstat) falls back to the path stat probe so the
    // observable branch structure is preserved (e.g. an unreadable
    // directory still takes the directory branch); a failing probe
    // folds into the 404 branch.
    let mut fh = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .ok()
    };
    let (is_dir, is_reg_file, size, mtime) = match fh.as_ref().and_then(fstat_attrs) {
        Some(a) => a,
        None => match path_attrs(&path) {
            Some(a) => a,
            None => return error_page(req.version, 404, req.keep_alive),
        },
    };

    // directory branch (cf. the static module: no trailing slash → 301; with trailing slash →
    // index lookup → autoindex → 403)
    let file_path = if is_dir {
        // the directory handle is not consumed (index candidates are
        // probed as before) — drop it to keep the fd table clean
        fh = None;
        if !uri_path.ends_with(b"/") {
            return redirect_dir(req, uri_path);
        }
        let mut found = None;
        for idx in index {
            let candidate = path.join(idx);
            if candidate.is_file() {
                found = Some(candidate);
                break;
            }
        }
        match found {
            Some(f) => f,
            None => {
                if req.autoindex {
                    return autoindex_listing(req, uri_path, &path);
                }
                return error_page(req.version, 403, req.keep_alive); // autoindex off by default
            }
        }
    } else if !is_reg_file {
        return error_page(req.version, 404, req.keep_alive);
    } else {
        path
    };

    // POST → 405 (cf. the static module's explicit rejection; the http layer already blocks non-GET/HEAD,
    // this branch is defense in depth)
    if req.method == Method::Post {
        return error_page(req.version, 405, false);
    }

    // file attributes (cf. of.size / of.mtime) — the fstat above
    // described the directory itself when the index branch resolved a
    // different candidate, so re-probe the resolved file there (cold
    // path; the direct-file case reuses the fstat attrs)
    let (size, mtime) = if file_path.as_path() != fs_path {
        match path_attrs(&file_path) {
            Some((_, _, s, m)) => (s, m),
            None => return error_page(req.version, 404, req.keep_alive),
        }
    } else {
        (size, mtime)
    };

    // ETag (cf. ngx_http_set_etag: `"<mtime hex>-<size hex>"` (with quotes,
    // cf. the format string "\"%xT-%xO\""), directive default off)
    let etag = if req.etag_enabled {
        Some(format!("\"{:x}-{:x}\"", mtime, size))
    } else {
        None
    };

    // ---- conditional requests (cf. ngx_http_not_modified_filter_module, same order) ----
    if req.version.major >= 1 {
        // If-Unmodified-Since: stale → 412
        if let Some(ius) = req.if_unmodified_since {
            let ius_secs = parse_http_time_lossy(ius);
            if ius_secs < mtime {
                return error_page(req.version, 412, req.keep_alive);
            }
        }
        // If-Match: mismatch → 412 (weak=0: no W/ prefix stripping)
        if let Some(im) = req.if_match {
            if !etag_matches(im, etag.as_deref(), false) {
                return error_page(req.version, 412, req.keep_alive);
            }
        }
        // If-Modified-Since / If-None-Match → 304 decision
        if req.if_modified_since.is_some() || req.if_none_match.is_some() {
            // test_if_modified (cf. not_modified_filter 141-166):
            // off → always serve; exact (default) → 304 only when ims == lm;
            // before → ims == lm or ims > lm → 304 (ims < lm → serve)
            let ims_modified = match (req.ims_mode, req.if_modified_since) {
                (_, None) => false,
                (crate::config::ImsMode::Off, Some(_)) => true,
                (crate::config::ImsMode::Exact, Some(v)) => parse_http_time_lossy(v) != mtime,
                (crate::config::ImsMode::Before, Some(v)) => parse_http_time_lossy(v) < mtime,
            };
            // test_if_match(weak=1): INM match → 304; mismatch → serve
            let inm_modified = req
                .if_none_match
                .map(|v| !etag_matches(v, etag.as_deref(), true))
                .unwrap_or(false);
            if !ims_modified && !inm_modified {
                return not_modified(req, mtime, etag.as_deref());
            }
        }
    }

    // ---- Range (cf. ngx_http_range_filter_module: only 200 candidates +
    // version >= 1.0; 304/412 already returned upstream) ----
    let mut resp = HttpResponse::new(req.version, 200);
    resp.headers
        .push(("Content-Type".into(), content_type(&file_path).into()));
    // Last-Modified always sent (cf. the static module last_modified_time = of.mtime)
    resp.headers
        .push(("Last-Modified".into(), format_http_date(mtime)));
    if let Some(e) = &etag {
        resp.headers.push(("ETag".into(), e.clone()));
    }
    resp.keep_alive = req.keep_alive;

    if req.version.major >= 1 {
        // max_ranges == 0 → Range handling disabled (cf.
        // ngx_http_range_filter_module line 166 passing the full response through)
        if let Some(range_hdr) = req.range.filter(|_| req.max_ranges > 0) {
            match parse_range(range_hdr, size, req.max_ranges) {
                RangeResult::Single(start, end) => {
                    // 206 Partial Content (cf. singlepart_header;
                    // stream [start, end) — io_uring async reads)
                    let end = (end as usize).min(size as usize);
                    let start = (start as usize).min(end);
                    let len = (end - start) as u64;
                    resp.status = 206;
                    resp.headers.push((
                        "Content-Range".into(),
                        format!("bytes {}-{}/{}", start, end.saturating_sub(1), size),
                    ));
                    resp.headers
                        .push(("Content-Length".into(), len.to_string()));
                    resp.file = Some(StreamedFile {
                        path: file_path.clone(),
                        offset: start as u64,
                        len,
                        gzip_level: None,
                        sendfile: false,
                        fh,
                    });
                    return resp;
                }
                RangeResult::Multi(ranges) => {
                    // 206 multipart/byteranges (cf.
                    // ngx_http_range_multipart_header/body: boundary
                    // segments + per-segment Content-Type/Content-Range + trailing
                    // "--boundary--"). Deviation: body materialized (range reads
                    // appended into the body) rather than nginx's in-file segment chain
                    let boundary = next_boundary();
                    let ctype = content_type(&file_path);
                    // range data materialized (cf. the nginx "whole body in a
                    // single buffer" constraint, materialized mirror); read failure →
                    // fall back to full 200 (defensive)
                    let mut parts: Option<Vec<Vec<u8>>> = None;
                    if let Ok(mut f) = std::fs::File::open(&file_path) {
                        use std::io::{Read, Seek, SeekFrom};
                        let mut buf_parts = Vec::with_capacity(ranges.len());
                        let mut ok = true;
                        for &(start, end) in &ranges {
                            let mut part = vec![0u8; (end - start) as usize];
                            if f.seek(SeekFrom::Start(start)).is_err()
                                || f.read_exact(&mut part).is_err()
                            {
                                ok = false;
                                break;
                            }
                            buf_parts.push(part);
                        }
                        if ok {
                            parts = Some(buf_parts);
                        }
                    }
                    let Some(parts) = parts else {
                        resp.headers.push(("Accept-Ranges".into(), "bytes".into()));
                        resp.headers
                            .push(("Content-Length".into(), size.to_string()));
                        resp.file = Some(StreamedFile {
                            path: file_path.clone(),
                            offset: 0,
                            len: size,
                            gzip_level: None,
                            sendfile: false,
                            fh,
                        });
                        return resp;
                    };
                    // top-level Content-Type replacement (cf.
                    // headers_out.content_type override to multipart)
                    for h in resp.headers.iter_mut() {
                        if h.0.eq_ignore_ascii_case("content-type") {
                            h.1 = format!("multipart/byteranges; boundary={}", boundary);
                        }
                    }
                    let mut body: Vec<u8> = Vec::new();
                    for ((start, end), part) in ranges.iter().zip(parts.iter()) {
                        // segment header (cf. boundary_header + content_range):
                        // CRLF "--<b>" CRLF "Content-Type: <t>" CRLF
                        // "Content-Range: bytes S-E/T" CRLF CRLF
                        body.extend_from_slice(b"\r\n--");
                        body.extend_from_slice(boundary.as_bytes());
                        body.extend_from_slice(b"\r\nContent-Type: ");
                        body.extend_from_slice(ctype.as_bytes());
                        body.extend_from_slice(b"\r\nContent-Range: bytes ");
                        body.extend_from_slice(
                            format!("{}-{}/{}", start, end - 1, size).as_bytes(),
                        );
                        body.extend_from_slice(b"\r\n\r\n");
                        body.extend_from_slice(part);
                    }
                    // closing boundary (cf. "--<b>--" CRLF)
                    body.extend_from_slice(b"\r\n--");
                    body.extend_from_slice(boundary.as_bytes());
                    body.extend_from_slice(b"--\r\n");
                    resp.status = 206;
                    // Content-Length override (cf. the multipart length precomputation)
                    resp.headers
                        .retain(|h| !h.0.eq_ignore_ascii_case("content-range"));
                    resp.headers
                        .push(("Content-Length".into(), body.len().to_string()));
                    resp.body = body;
                    return resp;
                }
                RangeResult::NotSatisfiable => {
                    // 416 (cf. range_not_satisfiable: Content-Range: bytes */size)
                    let mut r = error_page(req.version, 416, req.keep_alive);
                    r.headers
                        .push(("Content-Range".into(), format!("bytes */{}", size)));
                    return r;
                }
                RangeResult::Full => {
                    // DECLINED (multi-range/out-of-bounds folded) → full 200 + Accept-Ranges
                    // (cf. the filter next_filter path)
                    resp.headers.push(("Accept-Ranges".into(), "bytes".into()));
                }
            }
        } else {
            // no Range header: 200 + Accept-Ranges (cf. allow_ranges=1)
            resp.headers.push(("Accept-Ranges".into(), "bytes".into()));
        }
    }

    // streaming file source (cf. the ngx_http output filter chain file source: Content-Length
    // explicit = size; http_server io_uring async chunked reads;
    // open failure (permissions etc.) → 404 from the http_server send side)
    resp.headers
        .push(("Content-Length".into(), size.to_string()));
    resp.file = Some(StreamedFile {
        // moved, not cloned: file_path is dead after this point on the
        // hot (no-range) path — one less PathBuf allocation per request
        path: file_path,
        offset: 0,
        len: size,
        gzip_level: None,
        sendfile: false,
        fh,
    });
    resp
}

// ---- branch construction ----

/// Percent-escape a URI path (mirrors `ngx_escape_uri` with
/// NGX_ESCAPE_URI: unescaped = RFC 1738 raw-unreserved — alphanumerics
/// plus `-` `.` `_` `~` — plus the `/` path separator; everything
/// else → `%XX`, including non-ASCII bytes).
fn escape_uri_raw(src: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = Vec::with_capacity(src.len());
    for &b in src {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
        if unreserved {
            out.push(b);
        } else {
            out.push(b'%');
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0xf) as usize]);
        }
    }
    out
}

fn redirect_dir(req: &StaticRequest, uri_path: &[u8]) -> HttpResponse {
    // cf. the ngx_http_static_module directory branch 159-203: the URI goes
    // through NGX_ESCAPE_URI then '/' is appended; args appended as-is (nginx does not escape args)
    let mut loc = escape_uri_raw(uri_path);
    loc.push(b'/');
    if let Some(args) = req.args {
        if !args.is_empty() {
            loc.push(b'?');
            loc.extend_from_slice(args);
        }
    }
    let mut resp = error_page(req.version, 301, req.keep_alive);
    resp.headers.push((
        "Location".into(),
        String::from_utf8_lossy(&loc).into_owned(),
    ));
    resp
}

/// 304 Not Modified (cf. the not_modified filter: clears
/// Content-Type/Content-Length; keeps Last-Modified/ETag; no body).
fn not_modified(req: &StaticRequest, mtime: u64, etag: Option<&str>) -> HttpResponse {
    let mut resp = HttpResponse::new(req.version, 304);
    resp.headers
        .push(("Last-Modified".into(), format_http_date(mtime)));
    if let Some(e) = etag {
        resp.headers.push(("ETag".into(), e.to_string()));
    }
    resp.keep_alive = req.keep_alive;
    resp
}

/// Month abbreviations (mirrors the `months[]` table of
/// ngx_http_autoindex_module.c).
const AUTOINDEX_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Display-name width (mirrors NGX_HTTP_AUTOINDEX_NAME_LEN = 32).
const AUTOINDEX_NAME_LEN: usize = 32;

/// Percent-escape a URI **component** (mirrors `ngx_escape_uri` with
/// NGX_ESCAPE_URI_COMPONENT: unreserved only — alphanumerics plus
/// `-` `.` `_` `~`; the `/` separator is escaped, unlike the URI
/// context used for redirects).
fn escape_uri_component(src: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(src.len());
    for &b in src {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
    out
}

/// Human-readable size (mirrors the autoindex K/M/G scaling with
/// rounding; `exact_size` directive not implemented — deviation).
fn autoindex_size(is_dir: bool, len: u64) -> String {
    const G: u64 = 1024 * 1024 * 1024;
    const M: u64 = 1024 * 1024;
    if is_dir {
        return "      -".to_string();
    }
    if len > G - 1 {
        let mut s = len / G;
        if len % G > G / 2 - 1 {
            s += 1;
        }
        format!("{:6}G", s)
    } else if len > M - 1 {
        let mut s = len / M;
        if len % M > M / 2 - 1 {
            s += 1;
        }
        format!("{:6}M", s)
    } else if len > 9999 {
        let mut s = len / 1024;
        if len % 1024 > 511 {
            s += 1;
        }
        format!("{:6}K", s)
    } else {
        format!(" {:6}", len)
    }
}

/// Directory listing in the nginx autoindex format (mirrors
/// `ngx_http_autoindex_html`): `<pre>` block with `<a href>` entries
/// padded to 32 display columns, a `dd-Mon-yyyy hh:mm` date column
/// (UTC — `autoindex_localtime` not implemented), and a human-readable
/// size column (`-` for directories).
fn autoindex_listing(req: &StaticRequest, uri_path: &[u8], dir: &Path) -> HttpResponse {
    let uri = String::from_utf8_lossy(uri_path).into_owned();
    let mut entries: Vec<(String, bool, u64, u64)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = e.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            entries.push((name, is_dir, size, mtime));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let uri_esc = html_escape(&uri);
    let mut body = String::new();
    body.push_str("<html>\r\n<head><title>Index of ");
    body.push_str(&uri_esc);
    body.push_str("</title></head>\r\n<body>\r\n<h1>Index of ");
    body.push_str(&uri_esc);
    body.push_str("</h1>\r\n<hr><pre><a href=\"../\">../</a>\r\n");

    for (name, is_dir, size, mtime) in &entries {
        // href: URI-component escaping; directory appends '/' (cf. nginx 545-560)
        body.push_str("<a href=\"");
        body.push_str(&escape_uri_component(name.as_bytes()));
        if *is_dir {
            body.push('/');
        }
        body.push_str("\">");
        // display name: >32 bytes truncated (29 chars + "..&gt;"); directory appends '/';
        // space-padded to 32 columns (cf. the NGX_HTTP_AUTOINDEX_NAME_LEN logic)
        let nb = name.as_bytes();
        let truncated = nb.len() > AUTOINDEX_NAME_LEN;
        let mut display = String::new();
        if truncated {
            let mut end = AUTOINDEX_NAME_LEN - 3;
            while end > 0 && !name.is_char_boundary(end) {
                end -= 1;
            }
            display.push_str(&html_escape(&name[..end]));
            display.push_str("..&gt;");
        } else {
            display.push_str(&html_escape(name));
            if *is_dir {
                display.push('/');
            }
            let pad = AUTOINDEX_NAME_LEN.saturating_sub(display.chars().count());
            for _ in 0..pad {
                display.push(' ');
            }
        }
        body.push_str(&display);
        body.push_str("</a> ");
        // date column: %02d-%s-%d %02d:%02d (UTC — autoindex_localtime not implemented)
        let days = (*mtime / 86400) as i64;
        let (y, m, d) = ngx_core::log::civil_from_days(days);
        let secs = mtime % 86400;
        body.push_str(&format!(
            "{:02}-{}-{} {:02}:{:02} ",
            d,
            AUTOINDEX_MONTHS[(m - 1) as usize],
            y,
            secs / 3600,
            (secs % 3600) / 60
        ));
        // size column
        body.push_str(&autoindex_size(*is_dir, *size));
        body.push_str("\r\n");
    }

    body.push_str("</pre><hr>\r\n</body>\r\n</html>\r\n");

    let mut resp = HttpResponse::new(req.version, 200);
    resp.headers
        .push(("Content-Type".into(), "text/html".into()));
    resp.body = body.into_bytes();
    resp.keep_alive = req.keep_alive;
    resp
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

// ---- conditional-request helpers ----

/// ngx_parse_http_time failure fold: returns 0 (cf. nginx parse failure → 0).
fn parse_http_time_lossy(v: &[u8]) -> u64 {
    std::str::from_utf8(v)
        .ok()
        .and_then(parse_http_time)
        .unwrap_or(0)
}

/// ETag matching (cf. ngx_http_test_if_match):
/// - `*` always matches (cf. source: checked before the etag NULL
///   check)
/// - resource has no etag (directive off) → no match
/// - comma-separated list compared item by item; `weak` (INM path)
///   strips the `W/` prefix of each list item (simplification:
///   per-item trim + full-string comparison, cf. nginx's prefix
///   strncmp loop)
fn etag_matches(list: &[u8], etag: Option<&str>, weak: bool) -> bool {
    if list.trim_ascii() == b"*" {
        return true;
    }
    let etag = match etag {
        Some(e) => e,
        None => return false,
    };
    let list_str = String::from_utf8_lossy(list);
    for item in list_str.split(',') {
        let mut item = item.trim();
        if weak && item.len() > 2 && item.starts_with("W/") {
            item = &item[2..];
        }
        if item == etag {
            return true;
        }
    }
    false
}

// ---- Range parsing ----

enum RangeResult {
    /// Single interval [start, end) (end is exclusive)
    Single(u64, u64),
    /// Multiple valid intervals (cf. ctx->ranges.nelts > 1 → multipart/byteranges)
    Multi(Vec<(u64, u64)>),
    /// Not satisfiable → 416
    NotSatisfiable,
    /// nginx NGX_DECLINED fold → full 200
    Full,
}

/// Boundary sequence number (cf. ngx_next_temp_number: monotonically
/// increasing decimal within the process; simplification: counted
/// from 0, not shared across workers — collision probability is
/// negligible).
fn next_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Range header parsing (rule by rule cf. ngx_http_range_parse;
/// multiple valid intervals → Multi). max = the clcf->max_ranges cap
/// (cf. line 387 `if (ranges-- == 0) return NGX_DECLINED` — more
/// valid intervals than the cap → DECLINED folded into a full 200).
fn parse_range(value: &[u8], size: u64, max: u64) -> RangeResult {
    // "bytes=" prefix (cf. p = value + 6); prefix mismatch → DECLINED
    let p = match value.strip_prefix(b"bytes=") {
        Some(p) => p,
        None => return RangeResult::Full,
    };

    let mut i = 0;
    let mut ranges: Vec<(u64, u64)> = Vec::new();

    loop {
        let start: u64;
        let mut end: u64;

        while i < p.len() && p[i] == b' ' {
            i += 1;
        }
        if i >= p.len() {
            return RangeResult::NotSatisfiable;
        }

        let suffix = p[i] == b'-';
        if !suffix {
            // start-end form
            let (s, ni) = match parse_digits(p, i) {
                Some(r) => r,
                None => return RangeResult::NotSatisfiable,
            };
            start = s;
            i = ni;
            while i < p.len() && p[i] == b' ' {
                i += 1;
            }
            if i >= p.len() || p[i] != b'-' {
                return RangeResult::NotSatisfiable;
            }
            i += 1;
            while i < p.len() && p[i] == b' ' {
                i += 1;
            }
            if i >= p.len() || p[i] == b',' {
                // "start-" (empty end) or "start," → end = size
                // (cf. *p == ',' || *p == '\0' → end = content_length)
                end = size;
            } else {
                let (e, ni) = match parse_digits(p, i) {
                    Some(r) => r,
                    None => return RangeResult::NotSatisfiable,
                };
                end = e;
                i = ni;
                while i < p.len() && p[i] == b' ' {
                    i += 1;
                }
                if i < p.len() && p[i] != b',' {
                    return RangeResult::NotSatisfiable;
                }
            }
        } else {
            // "-suffix" form
            i += 1;
            let (e, ni) = match parse_digits(p, i) {
                Some(r) => r,
                None => return RangeResult::NotSatisfiable,
            };
            end = e;
            i = ni;
            while i < p.len() && p[i] == b' ' {
                i += 1;
            }
            if i < p.len() && p[i] != b',' {
                return RangeResult::NotSatisfiable;
            }
            start = size.saturating_sub(end);
            end = size;
        }

        // found: clamp (cf. end >= CL → end = CL; else end++)
        if end >= size {
            end = size;
        } else {
            end += 1;
        }
        if start < end {
            // valid-range collection (cf. the ranges->elts push + limit check —
            // the max+1-th range over the limit → DECLINED folded to full 200)
            ranges.push((start, end));
            if ranges.len() as u64 > max {
                return RangeResult::Full;
            }
        } else if start == 0 {
            // cf.: start == 0 and start >= end → DECLINED
            return RangeResult::Full;
        }

        if i < p.len() && p[i] == b',' {
            i += 1;
            continue;
        }
        break;
    }

    match ranges.len() {
        0 => RangeResult::NotSatisfiable,
        1 => RangeResult::Single(ranges[0].0, ranges[0].1),
        _ => RangeResult::Multi(ranges),
    }
}

/// Decimal digit parsing (a u64 simplification of the cutoff/cutlim
/// overflow guard: overflow saturates; the subsequent
/// clamp/comparison fold matches nginx's NOT_SAT result).
fn parse_digits(p: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    let start = i;
    while i < p.len() && p[i].is_ascii_digit() {
        v = v.saturating_mul(10).saturating_add((p[i] - b'0') as u64);
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((v, i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn base_req<'a>() -> StaticRequest<'a> {
        StaticRequest {
            method: Method::Get,
            version: HttpVersion::HTTP_1_1,
            keep_alive: true,
            etag_enabled: false,
            autoindex: false,
            ims_mode: crate::config::ImsMode::Exact,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            args: None,
            range: None,
            if_modified_since: None,
            if_none_match: None,
            if_match: None,
            if_unmodified_since: None,
        }
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ioring-ngx-static-test-{}", name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hello.html"), b"<h1>hi</h1>").unwrap();
        fs::write(dir.join("big.txt"), b"0123456789").unwrap();
        dir
    }

    #[test]
    fn content_type_table() {
        assert_eq!(content_type(Path::new("a.html")), "text/html");
        assert_eq!(content_type(Path::new("a.htm")), "text/html");
        assert_eq!(content_type(Path::new("a.css")), "text/css");
        assert_eq!(content_type(Path::new("a.js")), "application/javascript");
        assert_eq!(content_type(Path::new("a.json")), "application/json");
        assert_eq!(content_type(Path::new("a.png")), "image/png");
        assert_eq!(content_type(Path::new("a.jpg")), "image/jpeg");
        assert_eq!(content_type(Path::new("a.jpeg")), "image/jpeg");
        assert_eq!(content_type(Path::new("a.svg")), "image/svg+xml");
        assert_eq!(content_type(Path::new("a.ico")), "image/x-icon");
        // other mime.types subset arms (cf. the vendor conf/mime.types)
        assert_eq!(content_type(Path::new("a.shtml")), "text/html");
        assert_eq!(content_type(Path::new("a.xhtml")), "application/xhtml+xml");
        assert_eq!(content_type(Path::new("a.txt")), "text/plain");
        assert_eq!(content_type(Path::new("a.gif")), "image/gif");
        assert_eq!(content_type(Path::new("a.svgz")), "image/svg+xml");
        assert_eq!(content_type(Path::new("a.woff")), "font/woff");
        assert_eq!(content_type(Path::new("a.woff2")), "font/woff");
        assert_eq!(content_type(Path::new("a.pdf")), "application/pdf");
        assert_eq!(content_type(Path::new("a.xyz")), "application/octet-stream");
        assert_eq!(content_type(Path::new("noext")), "application/octet-stream");
    }

    #[test]
    fn map_uri_basic() {
        let root = Path::new("/srv/www");
        assert_eq!(
            map_uri_to_path(root, b"/index.html"),
            Some(PathBuf::from("/srv/www/index.html"))
        );
        assert_eq!(map_uri_to_path(root, b"/"), Some(root.to_path_buf()));
        assert_eq!(
            map_uri_to_path(root, b"/a/b.txt"),
            Some(PathBuf::from("/srv/www/a/b.txt"))
        );
    }

    #[test]
    fn map_uri_rejects_dotdot() {
        assert_eq!(map_uri_to_path(Path::new("/srv"), b"/../etc/passwd"), None);
        assert_eq!(map_uri_to_path(Path::new("/srv"), b"/a/../../b"), None);
    }

    #[test]
    fn serve_file_200_with_headers() {
        let dir = test_dir("200");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &base_req());
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"<h1>hi</h1>");
        assert!(resp
            .headers
            .iter()
            .any(|(n, v)| n == "Content-Type" && v == "text/html"));
        // Last-Modified always sent (cf. the static module)
        assert!(resp.headers.iter().any(|(n, _)| n == "Last-Modified"));
        // Accept-Ranges: bytes (cf. allow_ranges=1)
        assert!(resp
            .headers
            .iter()
            .any(|(n, v)| n == "Accept-Ranges" && v == "bytes"));
        // etag default off → no ETag
        assert!(!resp.headers.iter().any(|(n, _)| n == "ETag"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_etag_on() {
        let dir = test_dir("etag");
        let mut req = base_req();
        req.etag_enabled = true;
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        // format "<mtime hex>-<size hex>" (cf. ngx_http_set_etag "%xT-%xO")
        let e = resp
            .headers
            .iter()
            .find(|(n, _)| n == "ETag")
            .map(|(_, v)| v.clone())
            .expect("ETag 头");
        assert!(e.starts_with('"') && e.ends_with('"'));
        let inner = &e[1..e.len() - 1];
        let (m, s) = inner.split_once('-').expect("mtime-size");
        // hello.html = b"<h1>hi</h1>" = 11 bytes
        assert_eq!(u64::from_str_radix(s, 16).unwrap(), 11, "size hex = 0xb");
        assert!(!m.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_directory_301_without_slash() {
        // directory exists but uri lacks the trailing slash → 301 (cf. the static module directory branch)
        let dir = test_dir("dir301");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("index.html"), b"idx").unwrap();
        let resp = serve(&dir, &["index.html".into()], b"/sub", &base_req());
        assert_eq!(resp.status, 301);
        let loc = resp
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .expect("Location");
        assert_eq!(loc, "/sub/");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autoindex_size_columns() {
        // cf. the ngx_http_autoindex_module size column (K/M/G rounding + directory placeholder)
        assert_eq!(autoindex_size(true, 0), "      -");
        assert_eq!(autoindex_size(false, 1), "      1");
        assert_eq!(autoindex_size(false, 9999), "   9999");
        assert_eq!(autoindex_size(false, 10_000), "    10K"); // 10000/1024≈9.77 → rounds to 10
        assert_eq!(autoindex_size(false, 1536), "   1536"); // ≤9999 → as-is (cf.: only >9999 goes to K)
        assert_eq!(autoindex_size(false, 10753), "    11K"); // remainder >511 → rounds +1
        assert_eq!(autoindex_size(false, 1024 * 1024), "     1M");
    }

    #[test]
    fn autoindex_long_name_truncated() {
        // >32-byte name → 29 chars + "..&gt;" (cf. NGX_HTTP_AUTOINDEX_NAME_LEN)
        let long = "a".repeat(40);
        let dir = test_dir("aitrunc");
        fs::write(dir.join(&long), b"x").unwrap();
        let mut req = base_req();
        req.autoindex = true;
        let resp = serve(&dir, &["index.html".into()], b"/", &req);
        let body = String::from_utf8_lossy(&resp.body).into_owned();
        assert!(body.contains(&"a".repeat(29)), "截断前缀");
        assert!(body.contains("..&gt;"), "截断标记");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_uri_raw_maps() {
        // cf. ngx_escape_uri NGX_ESCAPE_URI: raw-unreserved kept,
        // the rest %XX (uppercase hex)
        assert_eq!(escape_uri_raw(b"aZ09-._~"), b"aZ09-._~");
        assert_eq!(escape_uri_raw(b"/a/b"), b"/a/b");
        assert_eq!(escape_uri_raw(b"my dir"), b"my%20dir");
        assert_eq!(escape_uri_raw(b"a+b=c&d"), b"a%2Bb%3Dc%26d");
        assert_eq!(escape_uri_raw(b"100%"), b"100%25");
        assert_eq!(escape_uri_raw("é".as_bytes()), b"%C3%A9");
    }

    #[test]
    fn serve_directory_301_escapes_uri() {
        // directory name with spaces → Location escaped (cf. the static module escape branch)
        let dir = test_dir("dir301esc");
        fs::create_dir_all(dir.join("my dir")).unwrap();
        let resp = serve(&dir, &["index.html".into()], b"/my dir", &base_req());
        assert_eq!(resp.status, 301);
        let loc = resp
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(loc, "/my%20dir/");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_directory_301_with_args() {
        let dir = test_dir("dir301args");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let mut req = base_req();
        req.args = Some(b"a=1");
        let resp = serve(&dir, &["index.html".into()], b"/sub", &req);
        assert_eq!(resp.status, 301);
        let loc = resp
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(loc, "/sub/?a=1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_directory_index_and_403() {
        let dir = test_dir("diridx");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("index.html"), b"idx").unwrap();

        // trailing slash + index hit
        let resp = serve(&dir, &["index.html".into()], b"/sub/", &base_req());
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"idx");

        // trailing slash + no index + autoindex off → 403
        fs::remove_file(dir.join("sub").join("index.html")).unwrap();
        let resp = serve(&dir, &["index.html".into()], b"/sub/", &base_req());
        assert_eq!(resp.status, 403);

        // autoindex on → 200 listing (add a normal file to verify the entry line)
        fs::write(dir.join("sub").join("a.txt"), b"x").unwrap();
        let mut req = base_req();
        req.autoindex = true;
        let resp = serve(&dir, &["index.html".into()], b"/sub/", &req);
        assert_eq!(resp.status, 200);
        let body = String::from_utf8_lossy(&resp.body).into_owned();
        assert!(body.contains("Index of /sub/"));
        // cf. ngx_http_autoindex_html: <pre> block + entry lines + parent-directory link
        assert!(body.contains("<hr><pre><a href=\"../\">../</a>"));
        assert!(body.contains("</pre><hr>"));
        // date column (dd-Mon-yyyy hh:mm) and size column (" -" directory placeholder)
        assert!(body.contains("</a> "));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_missing_404() {
        let dir = test_dir("404");
        let resp = serve(&dir, &["index.html".into()], b"/nope.txt", &base_req());
        assert_eq!(resp.status, 404);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conditional_if_modified_since_304() {
        let dir = test_dir("ims");
        let meta = fs::metadata(dir.join("hello.html")).unwrap();
        let lm = format_http_date(
            meta.modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        );

        // If-Modified-Since == mtime → 304 (exact semantics)
        let mut req = base_req();
        req.if_modified_since = Some(lm.as_bytes());
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 304);
        assert!(resp.body.is_empty());
        // 304 has no Content-Type (cf. clear_content_type/length)
        assert!(!resp.headers.iter().any(|(n, _)| n == "Content-Type"));
        // Last-Modified kept
        assert!(resp.headers.iter().any(|(n, _)| n == "Last-Modified"));

        // If-Modified-Since earlier than mtime → 200 (ims < lm → modified)
        let mut req2 = base_req();
        req2.if_modified_since = Some(b"Thu, 01 Jan 1970 00:00:00 GMT");
        let resp2 = serve(&dir, &["index.html".into()], b"/hello.html", &req2);
        assert_eq!(resp2.status, 200);

        // exact (default): ims > lm → serve (cf. nginx 1.27.4:
        // the EXACT branch treats ims != lm as modified)
        let future = format_http_date(4102444800); // 2100-01-01 UTC
        let mut req3 = base_req();
        req3.if_modified_since = Some(future.as_bytes());
        let resp3 = serve(&dir, &["index.html".into()], b"/hello.html", &req3);
        assert_eq!(resp3.status, 200, "exact：ims > lm → serve");

        // before: ims > lm → 304 (cf. the old substring semantics)
        let mut req4 = base_req();
        req4.ims_mode = crate::config::ImsMode::Before;
        req4.if_modified_since = Some(future.as_bytes());
        let resp4 = serve(&dir, &["index.html".into()], b"/hello.html", &req4);
        assert_eq!(resp4.status, 304, "before：ims > lm → 304");

        // off: any ims → serve (cf. NGX_HTTP_IMS_OFF)
        let mut req5 = base_req();
        req5.ims_mode = crate::config::ImsMode::Off;
        req5.if_modified_since = Some(lm.as_bytes());
        let resp5 = serve(&dir, &["index.html".into()], b"/hello.html", &req5);
        assert_eq!(resp5.status, 200, "off：恒 serve");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conditional_if_none_match_304() {
        let dir = test_dir("inm");
        let mut req = base_req();
        req.etag_enabled = true;

        // fetch the real etag first
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        let etag = resp
            .headers
            .iter()
            .find(|(n, _)| n == "ETag")
            .map(|(_, v)| v.clone())
            .expect("ETag");

        // INM match → 304
        req.if_none_match = Some(etag.as_bytes());
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 304);

        // INM mismatch → 200
        req.if_none_match = Some(b"\"deadbeef-dead\"");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 200);

        // INM "*" → always matches → 304 (cf. test_if_match preceding the etag NULL check)
        req.if_none_match = Some(b"*");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 304);

        // INM list containing a match → 304
        let mut list = b"\"nope-nope\", ".to_vec();
        list.extend_from_slice(etag.as_bytes());
        req.if_none_match = Some(&list);
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 304);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conditional_if_match_412() {
        let dir = test_dir("im412");
        let mut req = base_req();

        // etag off + If-Match → 412 (cf. etag NULL → test 0)
        req.if_match = Some(b"\"anything\"");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 412);

        // etag on + match → 200; "*" → 200
        req.etag_enabled = true;
        req.if_match = None; // clear the old value; fetch the real etag first
        let resp0 = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        let etag = resp0
            .headers
            .iter()
            .find(|(n, _)| n == "ETag")
            .map(|(_, v)| v.clone())
            .expect("ETag");
        req.if_match = Some(etag.as_bytes());
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 200);
        req.if_match = Some(b"*");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conditional_if_unmodified_since_412() {
        let dir = test_dir("ius");
        let mut req = base_req();
        // IUS earlier than mtime → 412
        req.if_unmodified_since = Some(b"Thu, 01 Jan 1970 00:00:00 GMT");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 412);
        // IUS in the future → keep serving
        req.if_unmodified_since = Some(b"Tue, 01 Jan 2080 00:00:00 GMT");
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_single_206() {
        let dir = test_dir("range206");
        let mut req = base_req();
        req.range = Some(b"bytes=2-5");
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 206);
        assert_eq!(resp.body, b"2345");
        let cr = resp
            .headers
            .iter()
            .find(|(n, _)| n == "Content-Range")
            .map(|(_, v)| v.clone())
            .expect("Content-Range");
        assert_eq!(cr, "bytes 2-5/10");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_open_end_and_suffix() {
        let dir = test_dir("rangeopen");
        // "bytes=8-" → last 2 bytes
        let mut req = base_req();
        req.range = Some(b"bytes=8-");
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 206);
        assert_eq!(resp.body, b"89");
        assert!(resp
            .headers
            .iter()
            .any(|(n, v)| n == "Content-Range" && v == "bytes 8-9/10"));

        // "bytes=-3" → last 3 bytes
        let mut req2 = base_req();
        req2.range = Some(b"bytes=-3");
        let resp2 = serve(&dir, &["index.html".into()], b"/big.txt", &req2);
        assert_eq!(resp2.status, 206);
        assert_eq!(resp2.body, b"789");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_not_satisfiable_416() {
        let dir = test_dir("range416");
        let mut req = base_req();
        // start >= size → 416 + Content-Range: bytes */size
        req.range = Some(b"bytes=20-30");
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 416);
        assert!(resp
            .headers
            .iter()
            .any(|(n, v)| n == "Content-Range" && v == "bytes */10"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_invalid_falls_back() {
        let dir = test_dir("rangefull");
        // illegal syntax (no digits) → 416 (cf. parse first char non-digit → NOT_SAT)
        let mut req = base_req();
        req.range = Some(b"bytes=abc");
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 416);

        // no prefix → ignored (full 200)
        let mut req2 = base_req();
        req2.range = Some(b"items=0-1");
        let resp2 = serve(&dir, &["index.html".into()], b"/big.txt", &req2);
        assert_eq!(resp2.status, 200);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Multiple intervals → 206 multipart/byteranges (byte-level
    /// format cf. ngx_http_range_multipart_header/body)
    #[test]
    fn range_multi_multipart_206() {
        let dir = test_dir("rangemulti");
        let mut req = base_req();
        req.range = Some(b"bytes=0-1,4-5");
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 206);
        let ctype = content_type(Path::new("big.txt"));
        let ct = resp
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone())
            .expect("Content-Type");
        assert!(ct.starts_with("multipart/byteranges; boundary="), "{}", ct);
        let boundary = ct.rsplit('=').next().unwrap().to_string();
        // byte-level structure (cf. boundary_header + content_range + closing)
        let expected = format!(
            "\r\n--{b}\r\nContent-Type: {t}\r\nContent-Range: bytes 0-1/10\r\n\r\n01\r\n--{b}\r\nContent-Type: {t}\r\nContent-Range: bytes 4-5/10\r\n\r\n45\r\n--{b}--\r\n",
            b = boundary,
            t = ctype
        );
        assert_eq!(String::from_utf8_lossy(&resp.body), expected);
        let cl = resp
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.clone())
            .expect("Content-Length");
        assert_eq!(cl, expected.len().to_string());
        // no top-level Content-Range (cf. the multipart path clearing it)
        assert!(!resp.headers.iter().any(|(n, _)| n == "Content-Range"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The max_ranges directive (cf. ngx_http_range_filter_module
    /// 166/387): 0 → Range processing disabled (full 200);
    /// over-limit multi-range → DECLINED folded into a full 200;
    /// multi-range within the limit → 206 multipart; a single range
    /// is unaffected by the limit (cf. single_range → ranges = 1).
    #[test]
    fn max_ranges_directive() {
        let dir = test_dir("maxranges");
        let mut req = base_req();

        // max_ranges = 0 → disabled (full 200, no Content-Range)
        req.range = Some(b"bytes=0-1,4-5");
        req.max_ranges = 0;
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 200);
        assert!(!resp.headers.iter().any(|(n, _)| n == "Content-Range"));

        // limit 1, two ranges → over limit DECLINED → full 200
        req.max_ranges = 1;
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 200, "超限多区间 → 完整 200");

        // limit 2, two ranges → within limit → 206 multipart
        req.max_ranges = 2;
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 206);

        // single range unaffected by the limit (cf. r->single_range → ranges = 1;
        // max_ranges = 1 with a single range still 206)
        req.range = Some(b"bytes=2-5");
        req.max_ranges = 1;
        let resp = serve(&dir, &["index.html".into()], b"/big.txt", &req);
        assert_eq!(resp.status, 206);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_405_defense() {
        let dir = test_dir("post405");
        let mut req = base_req();
        req.method = Method::Post;
        let resp = serve(&dir, &["index.html".into()], b"/hello.html", &req);
        assert_eq!(resp.status, 405);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Regex-location alias capture expansion (cf. ngx_http_sub_variables).
    #[test]
    fn expand_alias_captures_unit() {
        let re = crate::config::compile_regex(r"^/img/(.+)\.txt$", false).unwrap();
        // $1 capture replacement
        assert_eq!(
            expand_alias_captures(Path::new("/pic/$1.txt"), Some(&re), b"/img/a.txt"),
            PathBuf::from("/pic/a.txt")
        );
        // multiple capture groups
        let re2 = crate::config::compile_regex(r"^/u/(\d+)/(\w+)$", false).unwrap();
        assert_eq!(
            expand_alias_captures(Path::new("/d/$1/$2"), Some(&re2), b"/u/42/x"),
            PathBuf::from("/d/42/x")
        );
        // miss → captures empty string
        assert_eq!(
            expand_alias_captures(Path::new("/d/$1"), Some(&re), b"/other"),
            PathBuf::from("/d/")
        );
        // no regex → defensive fallback to the alias itself
        assert_eq!(
            expand_alias_captures(Path::new("/d/"), None, b"/img/a"),
            PathBuf::from("/d/")
        );
    }

    /// Multi-character variable-name forms (cf. nginx's `$10`
    /// multi-digit parsing and `${1}` braces): consecutive digits /
    /// `${N}` / alphabetic names kept literal.
    #[test]
    fn expand_alias_multichar_vars() {
        // three-capture-group regex
        let re = crate::config::compile_regex(r"^/p/(\w+)/(\w+)/(\w+)$", false).unwrap();
        // consecutive-digit parse: `$12` parses as variable 12 (group absent → empty) —
        // not the old behavior's `$1` + literal "2" (which would yield "/d/a2")
        assert_eq!(
            expand_alias_captures(Path::new("/d/$12"), Some(&re), b"/p/a/b/c"),
            PathBuf::from("/d/")
        );
        // groups 2/3 replaced normally
        assert_eq!(
            expand_alias_captures(Path::new("/d/$2-$3"), Some(&re), b"/p/a/b/c"),
            PathBuf::from("/d/b-c")
        );
        // brace form: ${1} equals $1; ${1}x disambiguates (x is not part of the capture name)
        assert_eq!(
            expand_alias_captures(Path::new("/d/${1}x"), Some(&re), b"/p/a/b/c"),
            PathBuf::from("/d/ax")
        );
        assert_eq!(
            expand_alias_captures(Path::new("/d/${2}"), Some(&re), b"/p/a/b/c"),
            PathBuf::from("/d/b")
        );
        // alphabetic name ${host} unsupported → kept literal (variable resolution layer deferred)
        assert_eq!(
            expand_alias_captures(Path::new("/d/${host}"), Some(&re), b"/p/a/b/c"),
            PathBuf::from("/d/${host}")
        );
        // $0 → empty (cf. undefined variable)
        assert_eq!(
            expand_alias_captures(Path::new("/d/$0x"), Some(&re), b"/p/a/b/c"),
            PathBuf::from("/d/x")
        );
    }

    #[test]
    fn map_alias_path_unit() {
        // uri minus the location prefix length, joined with alias (cf. uri[alias..])
        let alias = Path::new("/data/pic/");
        assert_eq!(
            map_alias_path(alias, b"/images/a.png", 8),
            PathBuf::from("/data/pic/a.png")
        );
        // directory (rest empty) → the alias itself
        assert_eq!(
            map_alias_path(alias, b"/images/", 8),
            PathBuf::from("/data/pic/")
        );
        // prefix-overrun defense (rest empty)
        assert_eq!(
            map_alias_path(alias, b"/im", 8),
            PathBuf::from("/data/pic/")
        );
    }

    #[test]
    fn etag_matches_unit() {
        // "*" always matches (including without etag)
        assert!(etag_matches(b"*", None, false));
        assert!(etag_matches(b"*", Some("\"a-b\""), true));
        // no etag → no match
        assert!(!etag_matches(b"\"a-b\"", None, false));
        // exact match
        assert!(etag_matches(b"\"a-b\"", Some("\"a-b\""), false));
        // list match
        assert!(etag_matches(b"\"x-y\", \"a-b\"", Some("\"a-b\""), false));
        // W/ prefix stripped (weak=1)
        assert!(etag_matches(b"W/\"a-b\"", Some("\"a-b\""), true));
        assert!(!etag_matches(b"W/\"a-b\"", Some("\"a-b\""), false));
    }

    /// Streaming gzip flag: materialize compresses the body — the h2
    /// frame construction sends the materialized body under the
    /// already-announced `Content-Encoding: gzip` (raw-body regression:
    /// browser inflate failure → blank page).
    #[test]
    fn materialize_applies_gzip_flag() {
        let dir = test_dir("gzip-flag");
        let content = vec![b'a'; 500];
        fs::write(dir.join("big-gz.txt"), &content).unwrap();
        let mut resp = HttpResponse::new(HttpVersion::HTTP_1_1, 200)
            .with_header("Content-Encoding", "gzip")
            .with_header("Transfer-Encoding", "chunked");
        resp.file = Some(StreamedFile {
            path: dir.join("big-gz.txt"),
            offset: 0,
            len: content.len() as u64,
            gzip_level: Some(4),
            sendfile: false,
            fh: None,
        });
        let out = materialize(resp);
        assert!(out.file.is_none());
        assert_eq!(&out.body[..2], &[0x1f, 0x8b], "gzip 魔数");
        let mut dec = std::io::BufReader::new(flate2::read::GzDecoder::new(&out.body[..]));
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut decoded).unwrap();
        assert_eq!(decoded, content, "解压后应与原文一致");
        let _ = fs::remove_dir_all(&dir);
    }

    /// No gzip flag → body stays raw (no compression, no header surgery).
    #[test]
    fn materialize_without_gzip_flag_is_raw() {
        let dir = test_dir("gzip-none");
        let mut resp = HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp.file = Some(StreamedFile {
            path: dir.join("hello.html"),
            offset: 0,
            len: 11,
            gzip_level: None,
            sendfile: false,
            fh: None,
        });
        let out = materialize(resp);
        assert_eq!(out.body, b"<h1>hi</h1>");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Open-first handle carry (cf. ngx_http_static_handler opening the
    /// file once in the handler context): a direct-file response carries
    /// the open handle and the carried handle reads the right bytes; the
    /// directory branch releases it; a missing file folds into 404 (the
    /// stat fallback also fails).
    #[test]
    fn serve_path_carries_open_handle() {
        let dir = test_dir("open-first");
        fs::write(dir.join("f.txt"), b"hello").unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        let req = base_req();
        let resp = serve_path(&dir.join("f.txt"), b"/f.txt", &[], &req);
        let f = resp.file.expect("直接文件应有 file 源");
        assert!(f.fh.is_some(), "直接文件应携带打开句柄");
        assert_eq!(f.len, 5);
        let data = read_at_all(f.fh.as_ref().unwrap(), 0, 5).unwrap();
        assert_eq!(data, b"hello");
        drop(f);
        // directory branch: 403 (autoindex off), no file source
        let resp2 = serve_path(&dir.join("d"), b"/d/", &[], &req);
        assert_eq!(resp2.status, 403);
        assert!(resp2.file.is_none());
        // missing file → 404
        let resp3 = serve_path(&dir.join("nope.txt"), b"/nope.txt", &[], &req);
        assert_eq!(resp3.status, 404);
        let _ = fs::remove_dir_all(&dir);
    }

    /// materialize reads through the carried handle when present (no
    /// second path open) — body identical to the path-based read.
    #[test]
    fn materialize_uses_carried_handle() {
        let dir = test_dir("mat-fh");
        fs::write(dir.join("x.txt"), b"xyz").unwrap();
        let req = base_req();
        let resp = serve_path(&dir.join("x.txt"), b"/x.txt", &[], &req);
        let out = materialize(resp);
        assert!(out.file.is_none());
        assert_eq!(out.body, b"xyz");
        let _ = fs::remove_dir_all(&dir);
    }
}

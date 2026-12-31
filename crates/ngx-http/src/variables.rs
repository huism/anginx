//! # Variable resolution (subset of ngx_http_variables)
//!
//! Mirrors nginx `src/http/ngx_http_variables.c`: the known-variable
//! table subset + the `${name}` brace form (ngx_http_script variable
//! name parsing). The general variable engine (index compilation /
//! script chains) is deferred — this subset covers what proxy_pass
//! variable URIs and config-time validation need.
//!
//! Known variables (cf. the common set of ngx_http_variables):
//! `$uri` `$document_uri` `$request_uri` `$host` `$request_method`
//! `$args` `$query_string` `$remote_addr` `$server_name` `$scheme`
//! `$http_<name>` (header name lowercased, '-'→'_' — cf. the
//! `$http_user_agent` form).
//!
//! Unknown variables: rejected by config-time validation
//! ([`known_variable`]); runtime expansion ([`expand`]) keeps them
//! literal (defense path).

/// Request context for variable resolution (a subset of the variable
/// sources carried by ngx_http_request_t).
pub struct VarCtx<'a> {
    /// Normalized URI path (`$uri`/`$document_uri` — cf. the
    /// normalized product of r->uri).
    pub uri: &'a [u8],
    /// Raw request URI (`$request_uri` — cf. r->unparsed_uri).
    pub raw_uri: &'a [u8],
    /// Query string (`$args`; `None` = no `?`).
    pub args: Option<&'a [u8]>,
    /// Request method name (`$request_method`).
    pub method: &'a str,
    /// Host header (preferred source for `$host` — cf. r->headers_in.host).
    pub host_header: Option<&'a str>,
    /// First non-wildcard name of the matched server (fallback
    /// source for `$host` — a semantic subset of cscf->name).
    pub server_name: Option<&'a str>,
    /// Client address string (`$remote_addr`).
    pub remote_addr: &'a str,
    /// Connection scheme (`$scheme`: "http"/"https").
    pub scheme: &'a str,
    /// Request-header lookup (`$http_<name>` — name lowercased, '-'→'_' form).
    pub header: &'a dyn Fn(&str) -> Option<&'a [u8]>,
}

/// Whether a variable name is known (config-time validation — cf.
/// the index-lookup failure EMERG "unknown variable" of
/// ngx_http_variables). An `http_` prefix marks a header variable
/// (any alphabetic name is known — cf. the dynamic header-variable
/// index of ngx_http_variables).
pub fn known_variable(name: &str) -> bool {
    matches!(
        name,
        "uri"
            | "document_uri"
            | "request_uri"
            | "host"
            | "request_method"
            | "args"
            | "query_string"
            | "remote_addr"
            | "server_name"
            | "scheme"
    ) || (name.starts_with("http_") && name.len() > 5 && is_letter_name(&name[5..]))
}

/// Alphabetic-name check (variable-name character set after `$`:
/// letters, digits, underscore — cf. ngx_http_script's variable-name
/// scan; the first character is not a digit).
fn is_letter_name(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    it.all(|c| c.is_alphanumeric() || c == '_')
}

/// Evaluates a single variable (a subset of ngx_http_variables' get
/// dispatch). Unknown → None (the caller keeps it literal —
/// defense).
pub fn resolve(name: &str, ctx: &VarCtx<'_>) -> Option<String> {
    match name {
        "uri" | "document_uri" => Some(String::from_utf8_lossy(ctx.uri).into_owned()),
        "request_uri" => {
            // cf. r->unparsed_uri: original URI + query string
            let mut v = String::from_utf8_lossy(ctx.raw_uri).into_owned();
            if let Some(a) = ctx.args {
                v.push('?');
                v.push_str(&String::from_utf8_lossy(a));
            }
            Some(v)
        }
        "host" => {
            // cf. $host: Host header (port-stripped, lowercased — cf.
            // ngx_http_validate_host's colon truncation) > server name >
            // fallback
            if let Some(h) = ctx.host_header {
                let h = crate::config::strip_host_port(h.trim());
                if !h.is_empty() {
                    return Some(h.to_lowercase());
                }
            }
            ctx.server_name.map(|s| s.to_string())
        }
        "request_method" => Some(ctx.method.to_string()),
        // cf. ngx_http_variable_args: no ? → empty string (not missing)
        "args" | "query_string" => {
            Some(String::from_utf8_lossy(ctx.args.unwrap_or(b"")).into_owned())
        }
        "remote_addr" => Some(ctx.remote_addr.to_string()),
        "server_name" => ctx.server_name.map(|s| s.to_string()),
        "scheme" => Some(ctx.scheme.to_string()),
        _ => {
            // $http_<name>: restore the name ('_'→'-', lowercase) then look up the header
            if let Some(hname) = name.strip_prefix("http_") {
                if !is_letter_name(hname) {
                    return None;
                }
                let hdr = hname.replace('_', "-");
                return (ctx.header)(&hdr).map(|v| String::from_utf8_lossy(v).into_owned());
            }
            None
        }
    }
}

/// Template expansion (`$name` / `${name}` substitution — cf. the
/// variable-segment evaluation of ngx_http_script; `$$` escapes to
/// a literal `$` — a subset of the script escape semantics).
/// Unknown variables stay literal (config-time validation has
/// already rejected them — defense path).
///
/// ```
/// use ngx_http::variables::{expand, VarCtx};
///
/// let hdr = |_n: &str| -> Option<&[u8]> { None };
/// let c = VarCtx {
///     uri: b"/u",
///     raw_uri: b"/u",
///     args: None,
///     method: "GET",
///     host_header: None,
///     server_name: None,
///     remote_addr: "1.2.3.4",
///     scheme: "http",
///     header: &hdr,
/// };
/// assert_eq!(expand(b"/u/$uri", &c), b"/u//u");
/// ```
pub fn expand(template: &[u8], ctx: &VarCtx<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(template.len());
    let mut i = 0;
    while i < template.len() {
        if template[i] == b'$' && i + 1 < template.len() {
            if template[i + 1] == b'$' {
                out.push(b'$'); // $$ escape
                i += 2;
                continue;
            }
            // variable-name scan (${...} or bare name)
            let (name, next) = if template[i + 1] == b'{' {
                // ${name}: up to the next '}'
                match template[i + 2..].iter().position(|&c| c == b'}') {
                    Some(rel) => {
                        let name =
                            String::from_utf8_lossy(&template[i + 2..i + 2 + rel]).into_owned();
                        (name, i + 2 + rel + 1)
                    }
                    None => {
                        // unclosed → literal (defensive)
                        out.push(b'$');
                        i += 1;
                        continue;
                    }
                }
            } else {
                // bare name: alphanumerics and underscore
                let mut j = i + 1;
                while j < template.len()
                    && (template[j].is_ascii_alphanumeric() || template[j] == b'_')
                {
                    j += 1;
                }
                if j == i + 1 {
                    out.push(b'$'); // non-punctuation after $ → literal
                    i += 1;
                    continue;
                }
                (String::from_utf8_lossy(&template[i + 1..j]).into_owned(), j)
            };
            match resolve(&name, ctx) {
                Some(v) => out.extend_from_slice(v.as_bytes()),
                None => {
                    // unknown → keep the literal $name (defensive — validated at config time)
                    out.extend_from_slice(&template[i..next]);
                }
            }
            i = next;
        } else {
            out.push(template[i]);
            i += 1;
        }
    }
    out
}

/// Template variable-name validation (config time — cf. the
/// ngx_http_script compile-time index-lookup failure EMERG).
/// Returns the first unknown variable name (None = all known / no
/// variables).
pub fn first_unknown_variable(template: &str) -> Option<String> {
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'$' {
                i += 2;
                continue;
            }
            let (name, next) = if bytes[i + 1] == b'{' {
                match bytes[i + 2..].iter().position(|&c| c == b'}') {
                    Some(rel) => (
                        String::from_utf8_lossy(&bytes[i + 2..i + 2 + rel]).into_owned(),
                        i + 2 + rel + 1,
                    ),
                    None => (String::new(), i + 1), // unclosed → literal at expansion time
                }
            } else {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j == i + 1 {
                    i += 1;
                    continue;
                }
                (String::from_utf8_lossy(&bytes[i + 1..j]).into_owned(), j)
            };
            if !name.is_empty() && !known_variable(&name) {
                return Some(name);
            }
            i = next;
        } else {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        uri: &'a [u8],
        raw: &'a [u8],
        args: Option<&'a [u8]>,
        hdr: &'a dyn Fn(&str) -> Option<&'a [u8]>,
    ) -> VarCtx<'a> {
        VarCtx {
            uri,
            raw_uri: raw,
            args,
            method: "GET",
            host_header: Some("Example.COM"),
            server_name: Some("srv.local"),
            remote_addr: "10.1.2.3",
            scheme: "https",
            header: hdr,
        }
    }

    #[test]
    fn resolve_known_set() {
        let hdr = |name: &str| -> Option<&[u8]> {
            match name {
                "user-agent" => Some(b"curl/8"),
                _ => None,
            }
        };
        // raw_uri = the path part (cf. the parser split); $request_uri is
        // restored to unparsed_uri form by resolve appending the query string
        let c = ctx(b"/a/b", b"/a/b", Some(b"x=1"), &hdr);
        assert_eq!(resolve("uri", &c).unwrap(), "/a/b");
        assert_eq!(resolve("document_uri", &c).unwrap(), "/a/b");
        assert_eq!(resolve("request_uri", &c).unwrap(), "/a/b?x=1");
        assert_eq!(resolve("host", &c).unwrap(), "example.com");
        assert_eq!(resolve("request_method", &c).unwrap(), "GET");
        assert_eq!(resolve("args", &c).unwrap(), "x=1");
        assert_eq!(resolve("query_string", &c).unwrap(), "x=1");
        assert_eq!(resolve("remote_addr", &c).unwrap(), "10.1.2.3");
        assert_eq!(resolve("server_name", &c).unwrap(), "srv.local");
        assert_eq!(resolve("scheme", &c).unwrap(), "https");
        assert_eq!(resolve("http_user_agent", &c).unwrap(), "curl/8");
        assert_eq!(resolve("no_such", &c), None);
        // Host header missing → server-name fallback
        let mut c2 = ctx(b"/", b"/", None, &hdr);
        c2.host_header = None;
        assert_eq!(resolve("host", &c2).unwrap(), "srv.local");
        // Host with port → $host strips the port (cf. ngx_http_validate_host)
        let mut c3 = ctx(b"/", b"/", None, &hdr);
        c3.host_header = Some("Example.COM:8080");
        assert_eq!(resolve("host", &c3).unwrap(), "example.com");
        // cf. ngx_http_variable_args: no ? → empty string
        assert_eq!(resolve("args", &c2).unwrap(), "");
        assert_eq!(resolve("query_string", &c2).unwrap(), "");
        assert_eq!(resolve("request_uri", &c2).unwrap(), "/");
    }

    #[test]
    fn expand_forms() {
        let hdr = |_n: &str| -> Option<&[u8]> { None };
        let c = ctx(b"/p/q", b"/p/q", None, &hdr);
        // bare name / ${} / $$ escape / unknown kept literal
        assert_eq!(expand(b"$uri", &c), b"/p/q");
        assert_eq!(expand(b"${uri}!", &c), b"/p/q!");
        assert_eq!(expand(b"$$uri", &c), b"$uri");
        assert_eq!(expand(b"a$remote_addr b", &c), b"a10.1.2.3 b");
        assert_eq!(expand(b"$unknown_var", &c), b"$unknown_var");
        assert_eq!(expand(b"plain", &c), b"plain");
        // ${} unclosed → literal $
        assert_eq!(expand(b"${uri", &c), b"${uri");
        // non-punctuation after $ → literal
        assert_eq!(expand(b"$-", &c), b"$-");
    }

    #[test]
    fn validate_template() {
        assert_eq!(first_unknown_variable("/u/$uri?$args"), None);
        assert_eq!(first_unknown_variable("${host}x$$y"), None);
        assert_eq!(first_unknown_variable("/$nope").as_deref(), Some("nope"));
        assert_eq!(first_unknown_variable("plain"), None);
    }

    #[test]
    fn known_variable_set() {
        assert!(known_variable("uri"));
        assert!(known_variable("http_user_agent"));
        assert!(known_variable("http_x_custom_header"));
        assert!(!known_variable("no_such"));
        assert!(!known_variable("http_")); // empty name
        assert!(!known_variable("http_9x")); // leading digit
    }
}

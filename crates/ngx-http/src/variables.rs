//! # Variable resolution (subset of ngx_http_variables)
//!
//! 对照 nginx `src/http/ngx_http_variables.c` 的已知变量表子集 +
//! `${name}` 大括号形态（ngx_http_script 的变量名解析）。通用变量
//! 引擎（索引编译/脚本链）为完整任务的后续阶段——本子集覆盖
//! proxy_pass 变量 URI 与配置期校验所需。
//!
//! 已知变量（对照 ngx_http_variables 常用集）：
//! `$uri` `$document_uri` `$request_uri` `$host` `$request_method`
//! `$args` `$query_string` `$remote_addr` `$server_name` `$scheme`
//! `$http_<name>`（头名小写、'-'→'_'——对照 `$http_user_agent` 形态）。
//!
//! 未知变量：配置期校验（[`known_variable`]）拒绝；运行期展开
//! （[`expand`]）保留字面（防御路径）。

/// 变量解析的请求上下文（对照 ngx_http_request_t 承载的变量源
/// 子集）。
pub struct VarCtx<'a> {
    /// 规范化 URI 路径（`$uri`/`$document_uri`——对照
    /// r->uri 规范化产物）。
    pub uri: &'a [u8],
    /// 原始请求 URI（`$request_uri`——对照 r->unparsed_uri）。
    pub raw_uri: &'a [u8],
    /// 查询串（`$args`；`None` = 无 `?`）。
    pub args: Option<&'a [u8]>,
    /// 请求方法名（`$request_method`）。
    pub method: &'a str,
    /// Host 头（`$host` 首选源——对照 r->headers_in.host）。
    pub host_header: Option<&'a str>,
    /// 匹配 server 的首个非通配名（`$host` 回退源——对照
    /// cscf->name 语义子集）。
    pub server_name: Option<&'a str>,
    /// 客户端地址串（`$remote_addr`）。
    pub remote_addr: &'a str,
    /// 连接 scheme（`$scheme`："http"/"https"）。
    pub scheme: &'a str,
    /// 请求头查找（`$http_<name>`——名小写、'-'→'_' 形态）。
    pub header: &'a dyn Fn(&str) -> Option<&'a [u8]>,
}

/// 变量名已知性（配置期校验——对照 ngx_http_variables 的索引
/// 查找失败 EMERG "unknown variable"）。`http_` 前缀为头变量
/// （任意字母名已知——对照 ngx_http_variables 的头变量动态索引）。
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

/// 字母名判定（`$` 后变量名字符集：字母数字下划线——对照
/// ngx_http_script 的变量名扫描；首字符非数字）。
fn is_letter_name(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    it.all(|c| c.is_alphanumeric() || c == '_')
}

/// 单变量求值（对照 ngx_http_variables 的 get 分派子集）。
/// 未知 → None（调用方保留字面——防御）。
pub fn resolve(name: &str, ctx: &VarCtx<'_>) -> Option<String> {
    match name {
        "uri" | "document_uri" => Some(String::from_utf8_lossy(ctx.uri).into_owned()),
        "request_uri" => {
            // 对照 r->unparsed_uri：原始 URI + 查询串
            let mut v = String::from_utf8_lossy(ctx.raw_uri).into_owned();
            if let Some(a) = ctx.args {
                v.push('?');
                v.push_str(&String::from_utf8_lossy(a));
            }
            Some(v)
        }
        "host" => {
            // 对照 $host：Host 头（小写）> server 名 > 回退
            if let Some(h) = ctx.host_header {
                let h = h.trim();
                if !h.is_empty() {
                    return Some(h.to_lowercase());
                }
            }
            ctx.server_name.map(|s| s.to_string())
        }
        "request_method" => Some(ctx.method.to_string()),
        // 对照 ngx_http_variable_args：无 ? 时返回空串（非缺失）
        "args" | "query_string" => {
            Some(String::from_utf8_lossy(ctx.args.unwrap_or(b"")).into_owned())
        }
        "remote_addr" => Some(ctx.remote_addr.to_string()),
        "server_name" => ctx.server_name.map(|s| s.to_string()),
        "scheme" => Some(ctx.scheme.to_string()),
        _ => {
            // $http_<name>：名还原（'_'→'-'、小写）后查头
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

/// 模板展开（`$name` / `${name}` 替换——对照 ngx_http_script 的
/// 变量段求值；`$$` 转义为字面 `$`——对照 script 的 escape 语义
/// 子集）。未知变量保留字面（配置期校验已拦截——防御路径）。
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
                out.push(b'$'); // $$ 转义
                i += 2;
                continue;
            }
            // 变量名扫描（${...} 或裸名）
            let (name, next) = if template[i + 1] == b'{' {
                // ${name}：至下一个 '}'
                match template[i + 2..].iter().position(|&c| c == b'}') {
                    Some(rel) => {
                        let name =
                            String::from_utf8_lossy(&template[i + 2..i + 2 + rel]).into_owned();
                        (name, i + 2 + rel + 1)
                    }
                    None => {
                        // 未闭合 → 字面（防御）
                        out.push(b'$');
                        i += 1;
                        continue;
                    }
                }
            } else {
                // 裸名：字母数字下划线
                let mut j = i + 1;
                while j < template.len()
                    && (template[j].is_ascii_alphanumeric() || template[j] == b'_')
                {
                    j += 1;
                }
                if j == i + 1 {
                    out.push(b'$'); // $ 后非标点 → 字面
                    i += 1;
                    continue;
                }
                (String::from_utf8_lossy(&template[i + 1..j]).into_owned(), j)
            };
            match resolve(&name, ctx) {
                Some(v) => out.extend_from_slice(v.as_bytes()),
                None => {
                    // 未知 → 保留字面 $name（防御——配置期已校验）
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

/// 模板变量名校验（配置期——对照 ngx_http_script 编译期索引查找
/// 失败 EMERG）。返回首个未知变量名（None = 全部已知/无变量）。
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
                    None => (String::new(), i + 1), // 未闭合 → 展开期字面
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
        // raw_uri = 路径部分（对照解析器拆分）；$request_uri 由
        // resolve 追加查询串还原 unparsed_uri 形态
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
        // Host 头缺失 → server 名回退
        let mut c2 = ctx(b"/", b"/", None, &hdr);
        c2.host_header = None;
        assert_eq!(resolve("host", &c2).unwrap(), "srv.local");
        // 对照 ngx_http_variable_args：无 ? → 空串
        assert_eq!(resolve("args", &c2).unwrap(), "");
        assert_eq!(resolve("query_string", &c2).unwrap(), "");
        assert_eq!(resolve("request_uri", &c2).unwrap(), "/");
    }

    #[test]
    fn expand_forms() {
        let hdr = |_n: &str| -> Option<&[u8]> { None };
        let c = ctx(b"/p/q", b"/p/q", None, &hdr);
        // 裸名 / ${} / $$ 转义 / 未知保留字面
        assert_eq!(expand(b"$uri", &c), b"/p/q");
        assert_eq!(expand(b"${uri}!", &c), b"/p/q!");
        assert_eq!(expand(b"$$uri", &c), b"$uri");
        assert_eq!(expand(b"a$remote_addr b", &c), b"a10.1.2.3 b");
        assert_eq!(expand(b"$unknown_var", &c), b"$unknown_var");
        assert_eq!(expand(b"plain", &c), b"plain");
        // ${} 未闭合 → 字面 $
        assert_eq!(expand(b"${uri", &c), b"${uri");
        // $ 后非标点 → 字面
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
        assert!(!known_variable("http_")); // 空名
        assert!(!known_variable("http_9x")); // 数字首字符
    }
}

//! 静态文件服务。
//!
//! 对照 nginx `src/http/modules/ngx_http_static_module.c` +
//! `ngx_http_map_uri_to_path`（src/http/ngx_http_request.c）+
//! index 模块（目录 → index.html）。
//!
//! # M3 简化决策
//!
//! - **同步文件读**（std::fs；io_uring 异步读 M4 切换——单线程事件循环
//!   下大文件会阻塞，记录为已知限制）
//! - 无 ETag/Last-Modified/304（M4）
//! - 无 autoindex（目录无 index → 403，对照 `autoindex off` 默认）
//! - 方法支持 GET/HEAD（其余 → 405，由 http 层判定；对照 static module
//!   只处理 GET/HEAD 后 NGX_DECLINED 的语义）

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::parse::HttpVersion;
use crate::response::HttpResponse;

/// Content-Type 推断（对照 vendor conf/mime.types 常用子集 +
/// `default_type application/octet-stream`）。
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

/// URI 路径 → 文件系统路径（对照 ngx_http_map_uri_to_path）。
///
/// 输入须为**归一化后**的 uri 路径段（`crate::uri::normalize` 产物，
/// `..` 已折叠）；纵深防御：仍含 `..` 段则拒绝（None）。
pub fn map_uri_to_path(root: &Path, uri_path: &[u8]) -> Option<PathBuf> {
    // 纵深防御：拒绝 .. 段（正常已被 normalize 折叠）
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

/// serve 结果。
pub enum ServeOutcome {
    /// 200 + 文件内容
    File(HttpResponse),
    /// 目录无 index（对照 autoindex off → 403）或路径拒绝
    Forbidden,
    /// 不存在 / 读取失败
    NotFound,
}

/// 静态服务主入口（对照 ngx_http_static_handler 的 GET/HEAD 路径）。
///
/// `uri_path`：归一化后的路径段（含前导 `/`）。
pub fn serve(
    root: &Path,
    index: &[String],
    uri_path: &[u8],
    version: HttpVersion,
    keep_alive: bool,
) -> ServeOutcome {
    let path = match map_uri_to_path(root, uri_path) {
        Some(p) => p,
        None => return ServeOutcome::Forbidden,
    };

    // 目录 → index 查找（对照 index 模块 + static handler 目录分支）
    let path = if path.is_dir() {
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
            None => return ServeOutcome::Forbidden, // autoindex off 默认
        }
    } else if !path.is_file() {
        return ServeOutcome::NotFound;
    } else {
        path
    };

    // M3：同步读（io_uring 异步读 M4）
    match std::fs::read(&path) {
        Ok(body) => {
            let mut resp = HttpResponse::new(version, 200);
            resp.headers
                .push(("Content-Type".into(), content_type(&path).into()));
            resp.body = body;
            resp.keep_alive = keep_alive;
            ServeOutcome::File(resp)
        }
        // 读取失败（权限等）：对照 nginx open 失败 → 404 路径
        Err(_) => ServeOutcome::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
        // 纵深防御：.. 段拒绝（normalize 应已折叠，此处双保险）
        assert_eq!(map_uri_to_path(Path::new("/srv"), b"/../etc/passwd"), None);
        assert_eq!(map_uri_to_path(Path::new("/srv"), b"/a/../../b"), None);
    }

    #[test]
    fn serve_file_200() {
        let dir = std::env::temp_dir().join("ioring-ngx-static-test-200");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hello.html"), b"<h1>hi</h1>").unwrap();

        match serve(
            &dir,
            &["index.html".into()],
            b"/hello.html",
            HttpVersion::HTTP_1_1,
            true,
        ) {
            ServeOutcome::File(resp) => {
                assert_eq!(resp.status, 200);
                assert_eq!(resp.body, b"<h1>hi</h1>");
                assert!(resp
                    .headers
                    .iter()
                    .any(|(n, v)| n == "Content-Type" && v == "text/html"));
            }
            other => panic!("意外: {:?}", matches!(other, ServeOutcome::File(_))),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_directory_index() {
        let dir = std::env::temp_dir().join("ioring-ngx-static-test-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("index.html"), b"idx").unwrap();

        // 目录 → index 命中
        match serve(
            &dir,
            &["index.html".into()],
            b"/sub",
            HttpVersion::HTTP_1_1,
            true,
        ) {
            ServeOutcome::File(resp) => assert_eq!(resp.body, b"idx"),
            other => panic!("意外: {:?}", matches!(other, ServeOutcome::File(_))),
        }
        // 无 index 的目录 → 403（autoindex off 默认）
        fs::remove_file(dir.join("sub").join("index.html")).unwrap();
        assert!(matches!(
            serve(
                &dir,
                &["index.html".into()],
                b"/sub",
                HttpVersion::HTTP_1_1,
                true
            ),
            ServeOutcome::Forbidden
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_missing_404() {
        let dir = std::env::temp_dir().join("ioring-ngx-static-test-404");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            serve(
                &dir,
                &["index.html".into()],
                b"/nope.txt",
                HttpVersion::HTTP_1_1,
                true
            ),
            ServeOutcome::NotFound
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}

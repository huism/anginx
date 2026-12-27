//! ngx-http：HTTP 协议与模块层。
//!
//! 对照 nginx `src/http/`：
//! - 请求解析状态机（`ngx_http_parse.c`）→ M3
//! - 请求处理（`ngx_http_request.c`）→ M3
//! - 核心模块（`ngx_http_core_module.c`：location/server 等）→ M3
//! - 功能模块（static/proxy/gzip/...）→ M3-M5

# nginx HTTP 层复刻设计要点（M3 参考）

> 🌐 **English** (default): [nginx-http-parsing](nginx-http-parsing.zh.md) | 中文

> 来源：对 vendor/nginx-1.27.4/src/http/ 的源码调研（2026-12-27，Explore agent）。
> M3 实现 HTTP 层时对照本文与 nginx 源码。

## 1. 请求行解析

源文件：`ngx_http_parse.c` → `ngx_http_parse_request_line()`；驱动函数
`ngx_http_request.c` → `ngx_http_process_request_line()`、`ngx_http_process_request_uri()`。

**状态机流转**（增量解析，跨 recv 保留 `r->state`，返回 NGX_AGAIN 表示未解析完）：

- `sw_start` → 首字符必须是 `[A-Za-z_-]`，否则 INVALID_METHOD；记录 `request_start`
- `sw_method` → 遇空格按长度 3~9 匹配方法名；字符集同样限 `[A-Za-z_-]`
- `sw_spaces_before_uri`：`/` 开头走普通路径；字母开头走 absolute-URI
  （`sw_schema`→`sw_schema_slash`→`sw_schema_slash_slash`→`sw_host*`→`sw_port`，
  支持 `[IP literal]`）；空格允许（多空格容错）
- `sw_after_slash_in_uri` / `sw_check_uri` / `sw_uri`：只记录标记不实际处理——
  `complex_uri`（含 `.`、`//`、`#`）、`quoted_uri`（含 `%`）、`plus_in_uri`（含 `+`）、
  `args_start`（`?` 位置）、`uri_ext`（最后一段扩展名）。
  用 256-bit `usual[]` 位图快速判定字符类别
- `sw_http_09`：URI 后无版本（空格 + CR/LF 直接结束）→ `http_minor = 9`
- 版本：逐字符匹配 `HTTP/`，major 只允许 1（>1 → INVALID_VERSION），
  minor 可累积到 99（>99 → INVALID_REQUEST）；最终 `http_version = major*1000 + minor`

**支持的方法**（硬编码 switch，共 17 个）：
GET PUT POST HEAD COPY MOVE LOCK MKCOL PATCH TRACE DELETE UNLOCK OPTIONS CONNECT
PROPFIND PROPPATCH。
注意：`ngx_methods_names[]` 数组（core_module.c:4597）只用于 `limit_except` 指令校验，
二者需分别维护。

**URI 后处理**（`ngx_http_process_request_uri`）：

- 有 `complex_uri || quoted_uri || empty_path_in_uri` 时拷贝到独立内存并跑
  `ngx_http_parse_complex_uri()`：`%XX` 解码（解码出 `%`/`#`/`\0` 保持转义原样；
  解码出 `?`、`+` 特殊处理）、`/./`、`/../` 折叠（`sw_dot`/`sw_dot_dot`，
  `..` 越界回退到上一个 `/`，越过 URI 头 → INVALID_REQUEST）、
  `merge_slashes`（默认 on，合并 `//`）、`#` 后内容截断（fragment 不发送）、
  `?` 后进入 args
- 无标记时直接借用原 buffer 指针（零拷贝语义，Rust 复刻需保证底层 buffer
  生命周期或用 Cow）
- `exten`（扩展名）用于静态文件 Content-Type 推断

**错误处理**（`process_request_line`）：

- 解析错误：INVALID_VERSION → **505**；其余（INVALID_METHOD/REQUEST/09_METHOD）→ **400**
- buffer 写满时调 `ngx_http_alloc_large_header_buffer(r, 1)`：单条请求行超过
  `large_client_header_buffers.size`（默认 **8192**）→ **414**
  （"client sent too long URI"）
- `http_version 9` 且 method != GET → INVALID_09_METHOD → 400
- HTTP/0.9 直接跳过 headers 处理进入 request 阶段
- 读超时（client_header_timeout，默认 **60s**）→ **408**

## 2. 请求头解析

源文件：`ngx_http_parse.c` → `ngx_http_parse_header_line()`；驱动
`ngx_http_request.c` → `ngx_http_process_request_headers()`、
`ngx_http_process_request_header()`。

**状态机**（8 状态）：
`sw_start → sw_name → sw_space_before_value → sw_value ⇄ sw_space_after_value → sw_almost_done`；
空行（sw_start 遇 CR/LF）返回 **NGX_HTTP_PARSE_HEADER_DONE**（=1，注意与错误码 10+ 区分）。
增量解析期间维护 `r->header_hash`（ngx_hash 增量）和 `lowcase_header[32]`
（NGX_HTTP_LC_HEADER_LEN=32，小写名超过 32 字节则低表失效，事后 `ngx_strlow` 重算）。

**语义细节**：

- 名字非法字符（非 lowcase 映射字符）不报错，只置 `invalid_header` 标记；
  `ignore_invalid_headers on`（默认）时静默丢弃该行，否则 INVALID_HEADER → 400
- `_` 下划线：`underscores_in_headers off`（默认）时置 invalid_header
- `\0` 出现在 name/value → INVALID_HEADER；value 内空格允许，仅 trim 首尾
- IIS 兼容：upstream 场景下 `HTTP/1.1 ...` 伪 header 行走 `sw_ignore_line` 丢弃
- 每行解析后查 `headers_in_hash` 分发到 handler（`ngx_http_headers_in[]` 表，request.c:76）

**数量/大小限制**：

- `client_header_buffer_size` 默认 **1k**（一个请求行+所有 header 的初始空间）
- `large_client_header_buffers` 默认 **4 × 8192**；header 行超 8192 或大 buffer
  用尽 → **494**（对外显示 **400**，body 用 494 错误页）
- headers 链表初始 size 20；**没有 header 数量上限**（nginx 本身不限个数，靠总大小约束）
- 请求头超时 → **408**；解析期错误 → **400**

**关键 header handler**（`process_request_header`，request.c:1988）：

- **Host**：重复 Host → 400；Host 值经 `validate_host`（去空格/端口、校验合法名）
  非法 → 400；HTTP/1.1 缺 Host → **400**；Host 还用于选 virtual server
- 唯一性 header（重复即 400，`process_unique_header_line`）：If-Modified-Since、
  If-Unmodified-Since、If-Match、If-None-Match、Content-Length、Content-Range、
  If-Range、Transfer-Encoding、Expect、Authorization
- 可重复 header（链表追加）：Connection、Content-Type、Range、TE、Upgrade、Keep-Alive 等
- Connection：子串匹配 "close"/"keep-alive"（大小写不敏感）设 `connection_type`
- Content-Length 解析失败 → 400；**chunked + Content-Length 同时出现 → 400**；
  Transfer-Encoding 在 HTTP/1.0 → 400；值非 chunked → **501**
- CONNECT / TRACE 方法 → **405**
- Expect: 100-continue 不在解析期处理，惰性到读 body 时
  （`ngx_http_test_expect`，request_body.c:935）才发 `HTTP/1.1 100 Continue\r\n\r\n`

## 3. 错误处理："场景 → 状态码"清单

（来源：ngx_http_request.c / ngx_http_core_module.c / ngx_http_special_response.c）

| 场景 | 状态码 |
|---|---|
| client_header_timeout / 读请求超时 | 408 |
| 请求行语法错误、无效 method、HTTP/0.9 非 GET | 400 |
| HTTP 版本 > 1.x | 505 |
| URI 超 large buffer（8k） | 414 |
| header 行超 8k / 大 buffer 耗尽 | 494（对外 400） |
| 重复 Host / 缺 Host(1.1) / 无效 Host / 重复唯一 header / Content-Length 非法 / chunked+CL 并存 | 400 |
| 未知 Transfer-Encoding | 501 |
| CONNECT / TRACE 方法 | 405 |
| Content-Length 超 client_max_body_size（默认 **1m**） | 413 |
| `internal` location 被外部直接访问 | 404 |
| rewrite/internal redirect 循环超过 10 次（NGX_HTTP_MAX_URI_CHANGES=10） | 500 |
| 精确匹配差一个 `/`（`/dir` vs location `/dir/`，auto_redirect on） | 301（Location 补 `/` + args） |
| 明文 HTTP 打到 HTTPS 端口 | 497（对外 400） |
| 客户端提前断开（未发响应前） | 499（仅记日志，不回包） |
| 特殊码 NGX_HTTP_CLOSE = 444：直接关连接不回响应 | — |
| POST 等带 body 请求出错时需 discard body 才能 keepalive | — |

注意 special_response.c 的映射：494/495/496/497 四个 nginx 内部码在 `error_page`
和 `r->err_status` 中都折算为 400，但内置错误页仍按 494~497 取。
400/408/413/414/494/497/500/501 触发时强制 `keepalive=0`。

## 4. location 匹配

源文件：`ngx_http_core_module.c` → `ngx_http_core_find_location()` /
`find_static_location()`；树构建在 `ngx_http.c` → `ngx_http_add_location()`、
`join_exact_locations()`、`create_locations_list()`、`create_locations_tree()`。

**匹配顺序**（`ngx_http_core_run_phases` 的 FIND_CONFIG 阶段调用）：

1. 静态匹配走 **radix tree（patricia trie）**，非前缀树：节点存压缩后的公共后缀
   （`name[1]` 柔性数组 + `len`），`left/right` 按字节序分叉，`tree` 指向同前缀的
   inclusive 子树。同名 exact/inclusive 先合并（join_exact_locations，重复同类报错）
2. 匹配语义（find_static_location）：
   - `len == node->len` 且 node->exact → **精确匹配，立即返回 NGX_OK**（`location = `）
   - `len >= node->len` 前缀命中：最长优先——沿 `tree` 子树继续向下找更长匹配
     （inclusive，NGX_AGAIN 继续嵌套查找）
   - `len + 1 == node->len` 且 auto_redirect → NGX_DONE → 301 重定向补 `/`
3. 静态未命中（NGX_DECLINED）→ 按声明顺序遍历 `regex_locations`（`~`/`~*` PCRE），
   **第一个命中的胜出**；`^~` 前缀命中则跳过 regex（noregex）
4. named location（`@name`）不走树，只在 internal redirect 时线性查 `named_locations` 哈希

**try_files**（`src/http/modules/ngx_http_try_files_module.c` →
`ngx_http_try_files_handler`）：按序对每个候选（支持变量拼接 script）：
`ngx_http_map_uri_to_path` 映射到文件系统路径（root/alias 处理）→ stat（缓存
open_file_cache）→ 存在且非目录（或 test_dir）则 `ngx_http_internal_redirect`
到新 URI；全部失败且最后是文件参数 → 404；最后是 URI 形式参数 → internal redirect
（常见 `/fall` 命名 location）。rewrite 循环上限 10 次防死循环
（post_rewrite_phase 检查 uri_changes）。

## 5. ngx_http_request_t 核心字段子集（Rust struct 建议）

（`ngx_http_request.h:380` 起，按主流程分组）

- **连接与生命周期**：`connection`（含 read/write event）、`pool`（内存池 →
  Rust 用 arena/每请求分配器）、`http_state`（状态枚举：READ_REQUEST/
  PROCESS_REQUEST/...）、`count`（引用计数）、`main/parent`（子请求链）、
  `posted_requests`
- **请求行**：`method`（bit 枚举）、`method_name`、`http_version`（major*1000+minor）、
  `uri`、`args`、`exten`、`unparsed_uri`、`schema`（absolute-URI 用）
- **请求头**：`headers_in`（`headers` 链表 + 常用 header 指针字段 +
  `server`/`content_length_n`/`connection_type`/`chunked`）、
  `headers_out`（status、content_type、content_length_n、location 等）
- **解析中间态**（可拆成独立 Parser struct）：`state`、`header_hash`、
  `lowcase_header[32]`、`header_in`（当前读 buffer）、`header_name_start/end`、
  `header_start/end`、`uri_start/uri_end/args_start`、`request_start/end`、
  `complex_uri/quoted_uri/plus_in_uri/empty_path_in_uri/invalid_header` 标志位
- **配置定位**：`loc_conf`（当前 location 配置）、`phase_handler`（阶段机索引）、
  `content_handler`、`internal`、`uri_changes`（剩余重定向次数，初始 11）、
  `named_location`
- **body**：`request_body`（含 `temp_file`、chunked 状态、`post_handler`）、
  `discard_body`、`reading_body`、`request_complete`
- **连接复用/收尾标志**：`keepalive`、`lingering_close`、`header_only`、
  `expect_tested`、`done`、`logged`、`err_status`
- **其他**：`start_sec/start_msec`（日志）、`limit_rate`、
  `cleanup` 链（析构回调 → Rust Drop）

## 复刻时的关键语义提醒

1. 请求行/头解析必须是**增量、可跨任意字节边界**的状态机（io_uring 分片读），
   解析状态存 request 上而非局部变量。
2. 大 buffer 升级语义：初始 1k buffer 装不下时把**未完成的半行**拷贝到 8k buffer
   继续，指针全部重定位（`alloc_large_header_buffer` 里逐字段平移），
   414/494 判定基于"半行已用长度 ≥ 8192"而非总长。
3. URI 零拷贝快路径：无 `%`、`.`、`//` 时直接引用原始 buffer；有则必须解码归一化
   （`..` 折叠可越界回退、`%2e%2e` 也参与折叠、解码后的 `%`/`#` 不再二次解码）。
4. 414/494 对外一律呈现 400（但用对应错误页 body），且都关 keepalive。
5. limit_except 的实现是"动态生成一个 noname location"，不是运行时方法检查；
   Rust 可直接用方法位掩码简化。
6. try_files/rewrite 必须实现 10 次 URI 变更上限。
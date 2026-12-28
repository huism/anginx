# nginx HTTP layer replication design notes (M3 reference)

> 🌐 **English** (default) | [中文](nginx-http-parsing.zh.md)

> Source: source-code survey of vendor/nginx-1.27.4/src/http/
> (2026-12-27, Explore agent). When implementing the M3 HTTP layer,
> consult this document alongside the nginx source.

## 1. Request line parsing

Source file: `ngx_http_parse.c` → `ngx_http_parse_request_line()`;
driver functions `ngx_http_request.c` →
`ngx_http_process_request_line()`, `ngx_http_process_request_uri()`.

**State machine flow** (incremental parsing, `r->state` carried across
recvs, NGX_AGAIN meaning "not fully parsed yet"):

- `sw_start` → first char must be `[A-Za-z_-]`, else INVALID_METHOD;
  records `request_start`
- `sw_method` → on space, matches the method name by length 3–9; the
  character set is likewise restricted to `[A-Za-z_-]`
- `sw_spaces_before_uri`: a leading `/` takes the normal path; a
  letter start takes the absolute-URI path (`sw_schema`→
  `sw_schema_slash`→`sw_schema_slash_slash`→`sw_host*`→`sw_port`,
  supporting `[IP literal]`); spaces allowed (tolerant of multiples)
- `sw_after_slash_in_uri` / `sw_check_uri` / `sw_uri`: only record
  flags without processing — `complex_uri` (contains `.`, `//`, `#`),
  `quoted_uri` (contains `%`), `plus_in_uri` (contains `+`),
  `args_start` (position of `?`), `uri_ext` (last-segment
  extension). A 256-bit `usual[]` bitmap quickly classifies characters
- `sw_http_09`: no version after the URI (space + CR/LF ends
  directly) → `http_minor = 9`
- Version: match `HTTP/` character by character, major only allows 1
  (>1 → INVALID_VERSION), minor accumulates up to 99 (>99 →
  INVALID_REQUEST); finally `http_version = major*1000 + minor`

**Supported methods** (hardcoded switch, 17 total):
GET PUT POST HEAD COPY MOVE LOCK MKCOL PATCH TRACE DELETE UNLOCK
OPTIONS CONNECT PROPFIND PROPPATCH.
Note: the `ngx_methods_names[]` array (core_module.c:4597) is only
used for `limit_except` directive validation — the two must be
maintained separately.

**URI post-processing** (`ngx_http_process_request_uri`):

- With `complex_uri || quoted_uri || empty_path_in_uri`, copy to
  separate memory and run `ngx_http_parse_complex_uri()`: `%XX`
  decoding (decoded `%`/`#`/`\0` stay escaped as-is; decoded `?`, `+`
  handled specially), `/./`, `/../` folding (`sw_dot`/`sw_dot_dot`,
  `..` out-of-bounds falls back to the previous `/`, crossing the URI
  head → INVALID_REQUEST), `merge_slashes` (default on, merges `//`),
  truncation after `#` (fragment never sent), everything after `?`
  becomes args
- Without flags, borrow the original buffer pointer directly
  (zero-copy semantics; a Rust replication must guarantee the
  underlying buffer's lifetime or use Cow)
- `exten` (extension) feeds static-file Content-Type inference

**Error handling** (`process_request_line`):

- Parse errors: INVALID_VERSION → **505**; the rest (INVALID_METHOD/
  REQUEST/09_METHOD) → **400**
- When the buffer fills, call
  `ngx_http_alloc_large_header_buffer(r, 1)`: a single request line
  exceeding `large_client_header_buffers.size` (default **8192**) →
  **414** ("client sent too long URI")
- `http_version 9` with method != GET → INVALID_09_METHOD → 400
- HTTP/0.9 skips header processing entirely, entering the request
  phase
- Read timeout (client_header_timeout, default **60s**) → **408**

## 2. Request header parsing

Source file: `ngx_http_parse.c` → `ngx_http_parse_header_line()`;
drivers `ngx_http_request.c` → `ngx_http_process_request_headers()`,
`ngx_http_process_request_header()`.

**State machine** (8 states):
`sw_start → sw_name → sw_space_before_value → sw_value ⇄ sw_space_after_value → sw_almost_done`;
a blank line (sw_start meeting CR/LF) returns
**NGX_HTTP_PARSE_HEADER_DONE** (=1, distinct from error codes 10+).
During incremental parsing, maintain `r->header_hash` (ngx_hash
incremental) and `lowcase_header[32]` (NGX_HTTP_LC_HEADER_LEN=32; if
the lowercased name exceeds 32 bytes the lowcase table is invalid and
recomputed later via `ngx_strlow`).

**Semantic details**:

- Illegal characters in the name (non-lowcase-mapping chars) don't
  error — they only set the `invalid_header` flag; with
  `ignore_invalid_headers on` (default) the line is silently dropped,
  otherwise INVALID_HEADER → 400
- `_` underscore: `underscores_in_headers off` (default) sets
  invalid_header
- `\0` in name/value → INVALID_HEADER; spaces inside values allowed,
  only leading/trailing trimmed
- IIS compatibility: in upstream scenarios a pseudo-header line
  `HTTP/1.1 ...` goes through `sw_ignore_line` and is dropped
- After each line is parsed, `headers_in_hash` dispatches to the
  handler (`ngx_http_headers_in[]` table, request.c:76)

**Count/size limits**:

- `client_header_buffer_size` default **1k** (initial space for one
  request line + all headers)
- `large_client_header_buffers` default **4 × 8192**; a header line
  over 8192 or large buffers exhausted → **494** (presented to the
  client as **400**, body uses the 494 error page)
- headers list initial size 20; **no header count limit** (nginx
  itself doesn't cap the count — total size constrains it)
- Header timeout → **408**; parse-time errors → **400**

**Key header handlers** (`process_request_header`, request.c:1988):

- **Host**: duplicate Host → 400; Host value goes through
  `validate_host` (strip spaces/port, validate a legal name), invalid
  → 400; HTTP/1.1 without Host → **400**; Host also selects the
  virtual server
- Uniqueness headers (duplicate → 400,
  `process_unique_header_line`): If-Modified-Since, If-Unmodified-Since,
  If-Match, If-None-Match, Content-Length, Content-Range, If-Range,
  Transfer-Encoding, Expect, Authorization
- Repeatable headers (appended to the list): Connection,
  Content-Type, Range, TE, Upgrade, Keep-Alive, etc.
- Connection: substring match on "close"/"keep-alive"
  (case-insensitive) sets `connection_type`
- Content-Length parse failure → 400; **chunked + Content-Length
  together → 400**; Transfer-Encoding on HTTP/1.0 → 400; value not
  chunked → **501**
- CONNECT / TRACE methods → **405**
- Expect: 100-continue is not handled at parse time — deferred to
  body read (`ngx_http_test_expect`, request_body.c:935), which then
  sends `HTTP/1.1 100 Continue\r\n\r\n`

## 3. Error handling: "scenario → status code" checklist

(Source: ngx_http_request.c / ngx_http_core_module.c /
ngx_http_special_response.c)

| Scenario | Status code |
|---|---|
| client_header_timeout / request read timeout | 408 |
| request-line syntax error, invalid method, HTTP/0.9 non-GET | 400 |
| HTTP version > 1.x | 505 |
| URI exceeds the large buffer (8k) | 414 |
| header line over 8k / large buffers exhausted | 494 (presented 400) |
| duplicate Host / missing Host (1.1) / invalid Host / duplicate unique header / illegal Content-Length / chunked+CL together | 400 |
| unknown Transfer-Encoding | 501 |
| CONNECT / TRACE methods | 405 |
| Content-Length over client_max_body_size (default **1m**) | 413 |
| `internal` location accessed directly from outside | 404 |
| rewrite/internal redirect loop over 10 times (NGX_HTTP_MAX_URI_CHANGES=10) | 500 |
| exact match off by one `/` (`/dir` vs location `/dir/`, auto_redirect on) | 301 (Location appends `/` + args) |
| plaintext HTTP hitting an HTTPS port | 497 (presented 400) |
| client disconnects early (before the response) | 499 (log only, no packet) |
| special code NGX_HTTP_CLOSE = 444: close the connection directly without responding | — |
| errors on body-carrying requests (POST etc.) require discarding the body for keepalive | — |

Note the special_response.c mapping: the four nginx-internal codes
494/495/496/497 are folded to 400 in both `error_page` and
`r->err_status`, but the built-in error pages still pick by
494–497. 400/408/413/414/494/497/500/501 force `keepalive=0`.

## 4. Location matching

Source files: `ngx_http_core_module.c` → `ngx_http_core_find_location()`
/ `find_static_location()`; tree building in `ngx_http.c` →
`ngx_http_add_location()`, `join_exact_locations()`,
`create_locations_list()`, `create_locations_tree()`.

**Match order** (called by the FIND_CONFIG phase of
`ngx_http_core_run_phases`):

1. Static matching uses a **radix tree (patricia trie)**, not a prefix
   tree: nodes store the compressed common suffix (`name[1]` flexible
   array + `len`), `left/right` branch by byte order, `tree` points to
   the inclusive subtree of the same prefix. Same-named exact/
   inclusive are merged first (join_exact_locations; duplicates of
   the same kind error out)
2. Matching semantics (find_static_location):
   - `len == node->len` and node->exact → **exact match, return
     NGX_OK immediately** (`location = `)
   - `len >= node->len` prefix hit: longest first — continue down the
     `tree` subtree for longer matches (inclusive, NGX_AGAIN continues
     nested lookup)
   - `len + 1 == node->len` with auto_redirect → NGX_DONE → 301
     redirect appending `/`
3. Static miss (NGX_DECLINED) → iterate `regex_locations` in
   declaration order (`~`/`~*` PCRE), **first hit wins**; a `^~`
   prefix hit skips regex (noregex)
4. Named locations (`@name`) don't go through the tree — only looked
up linearly in the `named_locations` hash on internal redirect

**try_files** (`src/http/modules/ngx_http_try_files_module.c` →
`ngx_http_try_files_handler`): for each candidate in order (variable
concatenation via script): `ngx_http_map_uri_to_path` maps to a
filesystem path (root/alias handling) → stat (open_file_cache) → if
present and not a directory (or test_dir), `ngx_http_internal_redirect`
to the new URI; all fail and the last argument is a file → 404; the
last argument is URI-shaped → internal redirect (commonly a `/fall`
named location). Rewrite loop capped at 10 to prevent infinite loops
(post_rewrite_phase checks uri_changes).

## 5. ngx_http_request_t core field subset (Rust struct suggestions)

(from `ngx_http_request.h:380`, grouped by main flow)

- **Connection & lifecycle**: `connection` (with read/write events),
  `pool` (memory pool → Rust arena/per-request allocator),
  `http_state` (state enum: READ_REQUEST/PROCESS_REQUEST/...),
  `count` (refcount), `main/parent` (subrequest chain),
  `posted_requests`
- **Request line**: `method` (bit enum), `method_name`,
  `http_version` (major*1000+minor), `uri`, `args`, `exten`,
  `unparsed_uri`, `schema` (for absolute-URI)
- **Request headers**: `headers_in` (`headers` list + common-header
  pointer fields + `server`/`content_length_n`/`connection_type`/
  `chunked`), `headers_out` (status, content_type, content_length_n,
  location, etc.)
- **Parsing intermediate state** (splittable into a standalone Parser
  struct): `state`, `header_hash`, `lowcase_header[32]`, `header_in`
  (current read buffer), `header_name_start/end`, `header_start/end`,
  `uri_start/uri_end/args_start`, `request_start/end`,
  `complex_uri/quoted_uri/plus_in_uri/empty_path_in_uri/invalid_header`
  flags
- **Config positioning**: `loc_conf` (current location config),
  `phase_handler` (phase machine index), `content_handler`,
  `internal`, `uri_changes` (remaining redirect count, initial 11),
  `named_location`
- **Body**: `request_body` (with `temp_file`, chunked state,
  `post_handler`), `discard_body`, `reading_body`, `request_complete`
- **Reuse/finalization flags**: `keepalive`, `lingering_close`,
  `header_only`, `expect_tested`, `done`, `logged`, `err_status`
- **Misc**: `start_sec/start_msec` (logging), `limit_rate`,
  `cleanup` chain (destructor callbacks → Rust Drop)

## Key semantic reminders for the replication

1. Request-line/header parsing must be an **incremental state machine
   spanning arbitrary byte boundaries** (io_uring fragmented reads);
   parsing state lives on the request, not in locals.
2. Large-buffer upgrade semantics: when the initial 1k buffer can't
   fit, the **incomplete half-line** is copied into an 8k buffer to
   continue, with all pointers relocated (field-by-field shifting in
   `alloc_large_header_buffer`); the 414/494 decision is based on
   "half-line used length ≥ 8192", not the total length.
3. URI zero-copy fast path: without `%`, `.`, `//`, reference the
   original buffer directly; with them, decode and normalize (the `..`
   fold can fall back out of bounds, `%2e%2e` participates in folding
   too, decoded `%`/`#` are never decoded twice).
4. 414/494 are always presented to clients as 400 (but with the
   corresponding error-page body), and both disable keepalive.
5. limit_except is implemented as "dynamically generating a noname
   location", not a runtime method check; Rust can simplify with a
   method bitmask directly.
6. try_files/rewrite must implement the 10-time URI-change cap.
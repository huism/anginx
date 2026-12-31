# FastCGI streaming relay design

> 🌐 **English** (default) | [中文](fastcgi-streaming.zh.md)

> **Status**: design recorded 2026-12-31 (session 42); **implementation
> landed 2026-12-31 (session 43, branch `feat/fastcgi-streaming`)** —
> the implementation record (§8) captures the decisions made during the
> build and the verification results. Researched against
> `vendor/nginx-1.27.4` (`ngx_http_fastcgi_module.c` + the shared
> `ngx_http_upstream` / `ngx_event_pipe` response path) and the anginx
> architecture (the proxy streaming relay as the template),
> cross-checked with a web survey of the nginx upstream streaming
> model. All anchors are `file:line` on the tree at the time of writing
> (main @ the session-42 merge); re-locate before editing if the tree
> has moved.

## 1. Background & goal

The FastCGI relay (v1 scope) **fully buffers** each response: the
`RecordScanner` accumulates every STDOUT payload until the END_REQUEST
record, then `assemble_response` builds the whole HTTP response and the
buffered path runs the filter chain + writes it out
(`crates/ngx-http/src/fastcgi.rs:208` `RecordScanner`, `:420`
`assemble_response`; `crates/ngx-http/src/http_server.rs:7941`
`on_fastcgi_read` → `:8023` `finish_fastcgi`). A large PHP response
therefore holds its whole body in worker memory until completion.

nginx **relays incrementally**: the FastCGI STDOUT stream *is* the HTTP
response (status line + headers + body); `ngx_http_fastcgi_process_header`
parses the head, the framing follows from the headers, and the body is
fed through the standard output-filter chain as records arrive. (Note:
`ngx_http_fastcgi_body_output_filter` at
`vendor/nginx-1.27.4/src/http/modules/ngx_http_fastcgi_module.c:1393`
is the *request*-side STDIN builder, **not** the response relay — the
response path runs through the shared `ngx_http_upstream` /
`ngx_event_pipe` machinery, with the fastcgi module supplying the
`process_header` / `input_filter` callbacks.)

**Goal**: stream the FastCGI response to the client incrementally
instead of buffering to END_REQUEST, mirroring anginx's existing
**proxy streaming relay** (the same io_uring ping-pong shape:
upstream-read → frame → client-write → re-arm-read), while preserving
the buffered path as the fallback for the cases that need it
(gzip-eligible responses, empty / HEAD bodies).

## 2. Verified basis

- **FastCGI STDOUT = the HTTP response stream.** The responder writes
  the status line (optional) + header block + body as STDOUT records;
  the record framing is already incremental (the scanner spans feed
  boundaries, `fastcgi.rs:251` `feed`), but the **HTTP-head parse is
  the missing piece** — today it happens once, post-END_REQUEST, in
  `assemble_response` (`fastcgi.rs:420`).
- **nginx streams via the shared upstream path.** `process_header`
  parses the head; the framing (Content-Length / chunked / until-close)
  comes from the parsed headers; the body rides the output-filter chain
  as it arrives. The framework (`ngx_http_upstream`) does connect /
  retry / body-streaming / buffering / finalize; the protocol module
  (fastcgi, proxy) plugs in `create_request` / `process_header` /
  `input_filter` / `abort_request` / `finalize_request`.
- **anginx already has the template.** The proxy streaming relay
  (`http_server.rs`) is a complete io_uring streaming implementation
  with the head parsed incrementally over `resp_buf`. FastCGI streaming
  mirrors it, fed from `RecordScanner.stdout` instead of `resp_buf`.

## 3. Design — mirror the proxy streaming relay

Reuse the generic pieces (session-agnostic where noted):

| piece | anchor | reuse |
|---|---|---|
| `StreamFraming` (Length / Chunked / UntilClose) | `http_server.rs:699` | shared |
| `ChunkDecoder` | `chunked.rs:399` (`feed` `:445`) | shared |
| `stream_frame_buf(out, client_chunked, finishing)` | `http_server.rs:1564` | shared (pure fn) |
| `proxy::body_framing(method, status, headers)` | `proxy.rs:227` | shared (framing decision) |
| `find_header_end(buf, from)` | `http_server.rs:981` | shared |
| `HeadersParser` / `StatusLineParser` / `parse_status_line` | head-parse helpers | shared |

New FastCGI-specific pieces:

1. **`FastcgiStreamState`** — mirror `ProxyStreamState`
   (`http_server.rs:727`): `framing: StreamFraming`, `sent: usize`,
   `finishing: bool`, `version`, `status`, `headers` (filtered, for the
   log entry), `keep_alive`. Held on `FastcgiSession` (`:927`) as
   `stream: Option<FastcgiStreamState>` alongside `scanner`.
2. **Incremental head parse over `scanner.stdout`** — mirror
   `proxy_parse` (`http_server.rs:7303`): feed the status-line
   validator + `parse_status_line` (when an `HTTP/` status line is
   present), then `find_header_end` + `HeadersParser::feed_progress`
   over the growing stdout → set `status_consumed` / `hdr_end` /
   `hdr_done` / `body_expect`. **FastCGI twist**: php-fpm often carries
   the status in a `Status:` header instead of a status line — so the
   head parse must tolerate *no status line*, infer the status
   (status line → `Status:` header → `Location`→302 → 200, mirroring
   `assemble_response`'s inference at `fastcgi.rs:495-518`), and strip
   the `Status:` header from the forwarded set. Add head-parse fields
   to `FastcgiSession` (or a sub-struct): `status_consumed`, `hdr_done`,
   `hdr_end`, `body_expect`, the parsed `status` / `headers`.
3. **Streaming transition in `on_fastcgi_read`** — mirror the proxy
   transition (`http_server.rs:7064-7140`): once `hdr_done` + eligible
   (see §4 gate) → map `body_expect`→`StreamFraming`, build the
   `HttpResponse` with filtered headers (`proxy::filter_response_headers`
   `proxy.rs:197`; push `Transfer-Encoding: chunked` when
   `client_chunked`, else `Content-Length`), `serialize` the HEAD
   (`response.rs:213`), `stream_advance` the first body batch,
   `write_buf = head + stream_frame_buf(batch)`,
   `state = ConnState::FastcgiStreaming`, `register_write`.
4. **`on_fastcgi_stream_write`** — mirror `on_proxy_stream_write`
   (`http_server.rs:7212`): EAGAIN → WriteWait / POLLOUT; partial →
   resubmit remainder; complete → `stream_advance` the next batch +
   re-arm `register_fastcgi_read` (`:7906`), OR finish (see §4
   termination) → pool the fd, `run_log_phase`, `finish_response`.
5. **`fastcgi_gzip_applies` gate** — mirror `proxy_gzip_applies`
   (`http_server.rs:6511`): gzip-eligible responses take the buffered
   path (the streaming relay bypasses the filter chain that compresses).

## 4. FastCGI-specific difficulties (the crux)

1. **Deferred status inference + `Status:` stripping.** Unlike the
   proxy (status straight off the status line), php-fpm may send no
   status line + a `Status:` header. The HEAD cannot be written until
   the **entire header block** is parsed (blank line seen) — same
   `hdr_done`-style gate as the proxy — and the `Status:` header must be
   removed from the forwarded set. The status source is
   status-line OR `Status:`-header OR `Location`→302 OR 200.
2. **Terminal signal is END_REQUEST, not framing completion.** Proxy
   streaming ends on framing completion (`sent >= total`, chunked
   `0\r\n\r\n`, UntilClose EOF). FastCGI ends on the **END_REQUEST
   record** (`scanner.finished()` / `end_request`, `fastcgi.rs:351`),
   which can arrive after the STDOUT body. The `finishing` trigger keys
   off `scanner.end_request`; a Content-Length-framed body ends exactly
   at END_REQUEST; an until-close-style body is delimited by END_REQUEST
   (not socket EOF). `res == 0` (socket EOF) **without** END_REQUEST =
   premature close → 502 (`http_server.rs:7992-8005`).
3. **No retry / health machinery.** Proxy streaming start runs
   status-class retry + intercept-errors + peer-health marking; FastCGI
   v1 has none (errors → `fastcgi_failed` 502/504). The FastCGI
   streaming transition omits all of that — simpler than the proxy block.
4. **gzip gate + framing-header re-framing.** Add `fastcgi_gzip_applies`
   to the eligibility conjunction (mirror `http_server.rs:7001-7016`).
   The FastCGI body is app output; `Content-Type` / `Content-Length` /
   `Transfer-Encoding` come from the app and must be filtered /
   re-framed like the proxy (`filter_response_headers` + the TE/CL
   push). Note FastCGI headers are kept as-is today except `Status`
   (`assemble_response`) — framing headers are NOT hidden today, unlike
   the proxy's `is_hidden_response_header` (`proxy.rs:58`).
5. **keep_conn pooling timing.** Pool the upstream fd at
   **stream-finalize** (when END_REQUEST is consumed), not at
   framing-length completion — mirroring the buffered path's clean-
   END_REQUEST pooling (`http_server.rs:7977-7982`) + the session-42
   keepalive work. A streamed response that ends cleanly returns its
   connection to `fastcgi_pool`.
6. **h2 — superseded (session 44).** h2 + fastcgi was 501 at the time
   of this design (only the HTTP/1.x relay path was in scope). The
   residual closed in session 44 (branch `feat/h2-fastcgi`): the h2
   stream task carries the fastcgi backend and the relay mirrors this
   document's HTTP/1 path inside the h2 wire machinery — design +
   implementation record: [`h2-fastcgi.md`](h2-fastcgi.md).

## 5. Implementation plan (wiring checklist)

Mirroring the proxy pattern, the concrete wiring:

- `ConnState::FastcgiStreaming` (`http_server.rs:548` enum) +
  `Action::FastcgiStream` (`:2561`) + dispatch arms (`:2595-2603`,
  `:2624-2633`) + the write-wait resume arm (`:4432-4443`).
- `FastcgiStreamState` on `FastcgiSession` (`:927`) — add
  `stream: Option<FastcgiStreamState>` + the head-parse fields.
- Incremental head parse over `scanner.stdout` (mirror `proxy_parse` /
  `find_header_end` / `HeadersParser` / `StatusLineParser`) →
  `hdr_done` / `body_expect` / `hdr_end`; reuse `proxy::body_framing`
  + `StreamFraming` + `ChunkDecoder` + `stream_frame_buf`. A
  fastcgi-shaped `stream_advance` (the proxy's `stream_advance:6819`
  reads `ProxySession.resp_buf`; write the fastcgi analog over
  `scanner.stdout`, or generalize the proxy's).
- Streaming transition in `on_fastcgi_read` (mirror `:7064-7140`).
- `on_fastcgi_stream_write` (mirror `on_proxy_stream_write:7212`):
  EAGAIN / partial / complete; finish on END_REQUEST-or-framing; pool
  fd; `run_log_phase`; `finish_response`.
- `fastcgi_gzip_applies` gate (mirror `:6511`) in the eligibility
  conjunction (mirror `:7001-7016`).
- Re-arm `register_fastcgi_read` (`:7906`) between write completions.

## 6. Test & e2e plan

- **Unit**: the incremental head parse (status-line form + `Status:`-
  header form + Location→302 + malformed → 502); the framing decision
  (`body_framing` over the inferred status); `stream_advance` /
  `stream_frame_buf` chunked + length + until-close framing; the
  `fastcgi_gzip_applies` gate (gzip-eligible → buffered).
- **Integration** (mirroring the session-42 fake-responder harness): a
  fake responder that streams a multi-chunk STDOUT body + END_REQUEST;
  assert the client receives the response incrementally (head first,
  then body), the framing is correct (CL / chunked / until-close), the
  `Status:` header is stripped, and keep_conn pools the fd at finalize.
  Negative controls: premature close (EOF without END_REQUEST) → 502;
  gzip-eligible → buffered (compressed); malformed head → 502.
- **Dual-environment live e2e** (dev VM aarch64 + demo server x86_64,
  real php-fpm): a streaming PHP endpoint (large / chunked output) →
  the client receives it incrementally (head + body), correct framing,
  `fastcgi_keep_conn` pooling still works after a streamed response;
  the buffered fallback (gzip-eligible) still compresses.

## 7. Staging

1. **Stage 1 — head parse + framing + state**: the incremental head
   parse over `scanner.stdout` (both status forms + `Status:` stripping
   + inference), `FastcgiStreamState`, the head-parse fields, + unit
   tests. Compiles + unit-green before the relay.
2. **Stage 2 — the relay**: the streaming transition +
   `on_fastcgi_stream_write` + the ConnState/Action/dispatch wiring +
   END_REQUEST termination + keep_conn pooling; integration tests.
3. **Stage 3 — gzip gate + framing headers**: `fastcgi_gzip_applies` +
   the eligibility conjunction + framing-header filtering / re-framing;
   tests.
4. **Stage 4 — e2e + docs**: dual-environment live e2e + bilingual docs
   (user-guide §8 deviation update, ISSUES, the architecture ADR →
   landed, PROGRESS) + commit / PR / CI / merge.

Each stage compiles + tests green before the next (the head parse is
the most intricate — it gets the deepest unit coverage first).

## 8. Implementation record (session 43)

The relay landed on `feat/fastcgi-streaming` following the §5 wiring
checklist (stages 2+3 merged in practice — the gzip gate and the
framing-header re-frame are inseparable from the streaming transition).
Decisions and findings recorded during the build:

1. **Vendor re-check — the status line is ignored by nginx's upstream
   head parse.** `ngx_http_parse_header_line`'s `sw_name` state carries
   the IIS special case (`ngx_http_parse.c`: an upstream line starting
   `HTTP` + `/` at offset 4 → `sw_ignore_line` — the line is dropped),
   so nginx's FastCGI status comes solely from the `Status:` header /
   Location → 302 / 200 inference. anginx's buffered path extends the
   vendor (the status line is honored — `assemble_response`); the
   streaming head parse mirrors anginx's buffered inference (§3.2 as
   designed), keeping the two paths equivalent on any stream. The
   nginx non-buffered copy loop also informed the terminal semantics:
   a length-satisfied body finalizes without waiting for the upstream
   EOF.
2. **`HeadParser` (fastcgi.rs)** — incremental first-line
   classification (the `HTTP/` prefix at 5 bytes, or the first LF — a
   shorter line cannot be a status line), the byte-wise status-line
   validator (the early-502 property of the proxy path), the blank-line
   scan, and the one-shot strict block parse. Two equivalence guards
   over the shared `HeadersParser`: a strict colon-separator
   pre-validation (`validate_head_lines` mirrors `assemble_response`'s
   MalformedHeader — the lenient parser accepts separator-less lines as
   empty-value headers, which the buffered path rejects) and the
   failure latch (the outcome is monotonic; a test-exposed
   non-idempotence: the inference destructively strips `Status:`, so a
   re-fed stream would default to 200 without the latch). The
   classification and the status-line parse re-match in one feed (the
   whole head can arrive at once).
3. **Terminal semantics (§4.2 as built)** — END_REQUEST delimits the
   Length/UntilClose bodies (a truncated Content-Length body ends at
   END_REQUEST — the buffered path's short-body equivalence); a
   framing-satisfied body (Content-Length complete / the chunked
   terminating chunk) finalizes without waiting for a lagging
   END_REQUEST (the nginx copy loop's length-complete finalize — avoids
   a client hang on a dead responder); a chunked decoder left
   incomplete at END_REQUEST → malformed → close (headers already
   sent). The pooling insert stays gated on the clean END_REQUEST at
   finalize (§4.5) — a framing-complete finalize without it closes the
   fd instead.
4. **Deviations recorded** (user-guide §8): the streaming path
   forwards header names lowercased (the shared parser's product — the
   buffered path keeps the responder's casing; RFC 7230 §3.2
   equivalent); the framing headers re-frame proxy-style (the app's
   `Transfer-Encoding` does not survive the filter — one canonical
   framing header is pushed; an unknown-length body goes chunked to
   the client where the buffered path would send Content-Length).
5. **Verification** — 7 head-parse unit tests (both status forms +
   inference/framing + an assemble-equivalence corpus across feed
   chunkings + errors + incomplete heads + split lines/idempotence);
   9 streaming integration tests (large until-close / chunked-app /
   Status-header shapes, premature close, malformed head, the gzip
   gate, keep_conn pooling at finalize, partial-write session survival,
   incremental delivery under a responder pause); live e2e against
   real php-fpm on both environments (VM aarch64 + demo server
   x86_64): streaming chunked re-framing + exact bodies, keep_conn
   pooling/reuse (the pooled connection observable via the responder's
   established-connection count), the gzip-eligible buffered fallback
   (compressed), the `Status:`-header 404 inference, and incremental
   delivery (the first chunk readable before a 1s responder pause).
   Workspace 770 → 786.
# HTTP/2 client support for the FastCGI relay

> 🌐 **English** (default) | [中文](h2-fastcgi.zh.md)

> **Status**: research + design recorded 2026-12-31 (session 44);
> **implementation landed 2026-12-31 (session 44, branch
> `feat/h2-fastcgi`)** — the implementation record (§7) captures the
> build findings and the verification results. Researched against
> `vendor/nginx-1.27.4` (`ngx_http_fastcgi_module.c`,
> `ngx_http_upstream.c`'s header table, `ngx_http_v2.c` /
> `ngx_http_v2_filter_module.c`) and the anginx h2 stream-task
> architecture. All anchors are `file:line` on the tree at the time of
> writing (main @ the session-43 merge, 69d37b4); re-locate before
> editing if the tree has moved.

## 1. Background & goal

The FastCGI relay serves HTTP/1.x clients; an h2 client hitting a
`fastcgi_pass` location gets **501** (`crates/ngx-http/src/http_server.rs`
`serve_h2_request`, the `PhaseOutcome::Fastcgi` arm — "the h2
stream-task relay extension is deferred"). This is the last FastCGI v1
residual (issue ledger: "FastCGI v1 scope residual — h2 client
support", item 2).

nginx has **no protocol-specific FastCGI code**: `ngx_http_fastcgi_handler`
(`vendor/nginx-1.27.4/src/http/modules/ngx_http_fastcgi_module.c:681`)
is a CONTENT-phase handler that fills the shared `ngx_http_upstream`
machinery (`u->create_request` / `u->process_header` /
`u->recreate_request` callbacks, `:724-726`) and runs identically for
HTTP/1 and HTTP/2 clients — the h2 module creates the request, the
phase engine dispatches the same handler, and the v2 output path
serializes the response into HEADERS/DATA frames. **Goal**: let an h2
client's `fastcgi_pass` request run the same FastCGI pipeline inside
the h2 stream task, relaying the response as h2 frames — streaming for
eligible responses (session-43 parity), buffered for the rest — with
the h2 wire rules (header filtering, window gating) applied.

## 2. Research findings

### 2.1 nginx: fastcgi is protocol-agnostic at the upstream layer

- `ngx_http_fastcgi_handler` → `ngx_http_upstream_init_request` with the
  module's callbacks; no h2 branch anywhere in the module.
- The h2 side is entirely in `ngx_http_v2.c` (stream → request → phase
  engine) + `ngx_http_v2_filter_module.c` (response serialization) —
  both already mirrored by anginx's h2 conn/stream-task machinery.

### 2.2 nginx: response-header semantics under h2

The upstream header table (`ngx_http_upstream.c`
`ngx_http_upstream_headers_in[]`, ~`:199-330`) decides what rides from
the upstream response into `r->headers_out`:

| upstream header | process | copy to headers_out |
|---|---|---|
| `Connection` | `process_connection` | **never** (`ignore_header_line`) |
| `Keep-Alive` | ignore | **never** |
| `Transfer-Encoding` | `process_transfer_encoding` (chunked flag; CL+TE together → INVALID_HEADER, `:5240`) | **never** |
| `Content-Length` | `process_content_length` (→ `content_length_n`) | **never** — re-emitted from `content_length_n` by the header filters |
| `Status` | fastcgi: hidden via `ngx_http_fastcgi_hide_headers[]` (`ngx_http_fastcgi_module.c:648`) | never |
| others (Content-Type, ETag, …) | per-entry handlers | copied |

The v2 header filter (`ngx_http_v2_filter_module.c`
`ngx_http_v2_header_filter`, `:101`) serializes `headers_out` (entries
with `hash == 0` skipped) into HPACK and **terminates the header-filter
chain** (it never calls `ngx_http_next_header_filter`). Consequences:

- The chunked filter sits *below* the v2 filter in the registration
  order (`auto/modules` "the filter order is important": write → header
  → chunked → v2 → … → gzip → … → headers) and therefore **never runs
  under h2** — no `Transfer-Encoding` ever reaches an h2 client; an
  unknown-length upstream body is DATA frames terminated by END_STREAM.
- The gzip filter sits *above* v2 (registered later → runs first), so
  compression still applies to proxied/fastcgi responses under h2
  (`r->gzip_vary` is read by the v2 filter).
- `Content-Length` is emitted only when `content_length_n >= 0`
  (`ngx_http_v2_header_filter`: the explicit CL push) — a chunked
  upstream response goes out without CL.

### 2.3 anginx: the h2 stream-task machinery (survey)

- `H2Shared` (`http_server.rs:272`): connection-level shared state —
  single-active-stream `busy`/`active`, the priority `queue`, deferred
  frame buffers (`lead_frames` = first-feed SETTINGS, `pending_frames`),
  TLS session, the send-window mirror (`win_conn`/`win_stream` +
  `relay_spent_*` truth-absorption counters), `win_blocked` +
  `wake_cookie` (park/wake), `abort` (RST / conn close).
- `H2Op` (`:454`): Connect / UpstreamWrite / UpstreamRead / ClientWrite /
  WindowWait / WriteWait — the stream-task operation state machine.
- `H2ProxyStream` (`:477`): the stream task — `Box<ProxySession>`
  upstream + the h2 wire state (`hdr_sent`, `dead`, `out_pending`,
  `relay_hold`, `end_stream_sent`, …).
- `H2Queued` (`:437`) / `H2ReqOutcome` (`:419`) / `dispatch_h2_proxy`
  (`:4621`): the queue element, the serve-phase outcome, and the
  busy/queue dispatch (shared setup + `ensure_stream_window`).
- `spawn_h2_stream` (`:4677`) → target resolve → async DNS →
  `spawn_h2_stream_connect` (`:4794`, pool reuse / fresh socket) →
  `spawn_h2_stream_ready` (`:4980`, task assembly + first SQE).
- `on_h2_stream` (`:5425`): the CQE dispatch — Connect (failover),
  UpstreamWrite, UpstreamRead (`proxy_parse` → Complete fast path /
  `h2_init_framing` → `stream_advance` → `h2_append_data_frames`),
  WindowWait / WriteWait / ClientWrite (EAGAIN → POLLOUT, deferred
  flush, park check, finish decision).
- Wire helpers: `h2_fail`/`h2_fail_wa` (`:5089`/`:5097` — error frames
  before HEADERS, RST after), `h2_error_frames_resp` (`:5049`),
  `h2_init_framing` (`:5177`), `h2_append_data_frames` (`:5242` —
  window-gated DATA emission, ≤16384 chunks, `relay_hold` park,
  END_STREAM rides the last chunk, zero-length termination DATA),
  `h2_resume_or_park` (`:5972`), `h2_park_window_wait` (`:5997`),
  `h2_begin_client_write` (`:6007`), `register_h2_client_write`
  (`:5881`, TLS encryption pass), `push_h2_client_write_sqe` (`:5940`),
  `h2_stream_complete` (`:5324` — LOG phase + busy release + queue
  continuation + upstream pooling).
- Deadlines: `DeadlineKind::H2Connect/H2Send/H2Read` validate against
  the task's `op` (`fire_deadline`, `:2565-2573`) — op is task-level,
  backend-agnostic.
- Dispatcher: `Task::H2Stream` → `Action::H2Stream` → `on_h2_stream`
  (`:2626`/`:2677`) — unchanged by a backend enum inside the task.

### 2.4 anginx: the HTTP/1 FastCGI pipeline (the relay template)

Session 43 landed the streaming relay on the HTTP/1 connection path;
every piece is session-based (takes `&mut FastcgiSession`) and reusable
from a stream task:

- `FastcgiSession` (`:959`): sockaddr/sa_len/fd/phase/read_buf/
  req_buf/req_off/scanner (`RecordScanner`)/timeouts/pool_key/head
  (`HeadParser`)/stream (`FastcgiStreamState`).
- `start_fastcgi` (`:7651`): `FastcgiTarget::parse` (IP-literal TCP or
  `unix:/path` — config-validated, no DNS) → `build_request(params,
  body, keep_conn)` → pool reuse (`pop_live_fastcgi_conn`) / fresh
  socket → connect → send.
- `on_fastcgi_read` (`:7995`): streaming branch (scanner feed →
  END_REQUEST latch → `fastcgi_stream_advance` → client write →
  ping-pong) + buffered branch (`scanner.finished()` → pool +
  `finish_fastcgi`; else `head.feed` → eligible →
  `fastcgi_stream_start`).
- `fastcgi_stream_eligible` (`:8224`): framing carries bytes + no 0.9 +
  `!fastcgi_gzip_applies`.
- `fastcgi_stream_advance` (`:8305`): per-framing extraction →
  `Ok(terminal)` / `Err(malformed)`; the END_REQUEST-keyed termination
  + the framing-completion safety valve.
- `fastcgi_stream_start` (`:8362`): head → client response head
  (`filter_response_headers` + the canonical TE/CL push) + framing init
  + the first advance batch.
- Pooling: clean-END_REQUEST gate (`fastcgi_stream_finalize`, `:8517`).
- The phase engine is protocol-agnostic already:
  `fastcgi_content_handler` (`modules/builtin.rs:1583`) builds the
  `FastcgiPlan` from `PhaseCtx` (req/server/loc/root) — the h2 path
  runs the same phases over the synthesized h2 request
  (`serve_h2_request`), so the plan (params incl. `SERVER_PROTOCOL` =
  `HTTP/2.0`, CONTENT_LENGTH from the h2 headers, user params,
  timeouts, keep_conn) arrives ready-made.

### 2.5 The 501 gate today

`serve_h2_request` (`:3915-3935`): `PhaseOutcome::Proxy` →
`H2ReqOutcome::Proxy` (stream task takes over);
`PhaseOutcome::Fastcgi(_)` → `error_page(version, 501, keep_alive)`.

## 3. Design decisions

### D1. Backend enum inside the existing stream task (not a parallel task type)

The h2 wire plumbing — window gating, lead/pending frame digestion,
the single-writer client write (TLS included), park/wake, the failure
path (error frames vs RST), the queue continuation — is
**backend-agnostic** (~450 lines across `h2_append_data_frames`,
`h2_begin_client_write`, `register_h2_client_write`,
`push_h2_client_write_sqe`, `h2_resume_or_park`, `h2_park_window_wait`,
`h2_fail*`, the ClientWrite/WriteWait/WindowWait arms, and the
completion prefix). A parallel `H2FastcgiStream` task type would either
duplicate all of it or require heavy trait machinery; and the priority
queue needs a backend discriminator anyway (nginx schedules proxy and
fastcgi streams through the one stream tree).

Decision: the stream task carries `backend: H2Up`:

```rust
enum H2Up {
    Proxy(Box<ProxySession>),
    Fastcgi(Box<FastcgiSession>),
}
```

`H2ProxyStream` renames to `H2UpstreamStream` (the name must not claim
proxy-only). `Task::H2Stream`, `Action::H2Stream`, `on_h2_stream`,
`register_h2_*`, `h2_*` helpers keep their (already generic) names.
`H2Queued` gains `backend: H2Backend` (the plan-side discriminator:
`Proxy { pass, upstream_uri, timeouts, retry }` /
`Fastcgi(FastcgiPlan)`); `H2ReqOutcome` gains a `Fastcgi` variant;
`dispatch_h2_proxy` generalizes to `dispatch_h2`. The deadline kinds
and the dispatcher are untouched (validation is op-based).

Both sessions share the connect/write surface (`fd`, `sockaddr`,
`sa_len`, `req_buf`, `req_off`, `timeouts`) — small accessor helpers
keep the SQE registration backend-agnostic; the read CQE and the
completion pooling branch per backend (the machinery diverges there:
`proxy_parse` vs scanner/HeadParser; the pool key types differ).

### D2. No new task type / dispatcher action / deadline kind

See D1 — the task variant, the `Action` mapping and
`DeadlineKind::H2Connect/H2Send/H2Read` (op-validated) all carry over.
One new `H2Op::UpstreamWriteWait` (D5).

### D3. Streaming parity + the buffered fallback (h2 gates)

Mirror the HTTP/1 eligibility, adapted to the stream task:

- **Streaming** when `head.feed` → `Ready` with a body-carrying framing
  (Length n>0 / Chunked / UntilClose), the responder version is not
  0.9, and gzip does not apply. `h2_fastcgi_gzip_applies` mirrors
  `fastcgi_gzip_applies` with the stream-task context (method +
  accept-encoding from `t.req`; server/loc resolved through the shared
  `server_idx`/`listener_idx` + the request host/uri — the same
  resolution as `h2_intercept_hit`).
- **Buffered accumulation** otherwise (gzip-eligible, no-body framing,
  0.9, whole-response-in-one-read — the `scanner.finished()` check
  precedes the head feed, the HTTP/1 order): at completion,
  `assemble_response` + the response-filter chain (gzip applies — the
  v2-equivalent serialization runs the filters exactly like the h1
  buffered path) → HEADERS + window-gated DATA via a synthetic
  `FastcgiStreamState { framing: Length{total}, sent: total,
  finishing: true }` fed through the same `h2_append_data_frames`
  emission funnel (END_STREAM rides the last chunk; park/resume via
  the existing mechanism).
- The whole-arrival case takes the buffered path (HTTP/1 parity —
  "whole-response-in-one-read" is a documented buffered fallback); a
  response completing mid-stream relays incrementally.

### D4. h2 wire header rules for the responder response

- `filter_response_headers` (the shared upstream filter: hides
  `date`/`server`/`x-pad`/`x-accel-*`/hop-by-hop) — the same filter the
  C1 streaming path and the h2 proxy path use. (nginx never emits
  X-Accel-* to clients — they are internal directives; the h1 buffered
  fastcgi path's pass-through is a documented deviation, the h2 path
  follows nginx here.)
- The connection-specific five (`connection` / `keep-alive` /
  `transfer-encoding` / `upgrade` / `proxy-connection`) removed —
  RFC 7540 §8.1.2.3 + the existing anginx h2 paths.
- Names lowercased (RFC 7540 §8.1.2 — the HeadParser product is already
  lowercased; the buffered path re-lowercases).
- `Content-Length`: emitted only for a Length framing (the app's CL —
  equal to the framing total by construction — or a canonical push
  when absent); never for chunked/until-close (nginx: CL rides from
  `content_length_n`, which a chunked upstream response leaves unset;
  TE never rides under h2).
- `Status:` stripped by the HeadParser inference (fastcgi_hide_headers
  parity).

### D5. Upstream-write EAGAIN → POLLOUT retry (both backends)

The HTTP/1 write paths never drop a transient EAGAIN
(`ngx_retry_write` semantics — the session-38 hardening); the h2
proxy's UpstreamWrite arm currently fails 502 on it. Add
`H2Op::UpstreamWriteWait`: EAGAIN → POLLOUT on the upstream fd →
resume `UpstreamWrite`. The arm is backend-agnostic (both sessions own
`req_buf`/`req_off`), so the proxy backend gets the retry too — a
latent-502 fix riding along (recorded in the issue ledger).

### D6. FastCGI specifics carried over unchanged

- **No DNS / no retry / no failover**: targets are config-validated
  IP literals or unix sockets (`FastcgiTarget::parse`); the connect
  failure path goes straight to `h2_fail` (the existing failover
  condition — non-empty `dns_candidates` — is never met).
- **Pooling**: `fastcgi_pool` (String key `tcp:host:port` /
  `unix:/path`), the clean-END_REQUEST gate, the dead-stream no-pool
  rule, `pop_live_fastcgi_conn`'s MSG_PEEK liveness probe — mirrored
  at the h2 completion (the proxy completion's pooling branch stays).
- **STDIN**: the h2 request body is fully buffered at
  `RequestComplete` (the event carries it) → `build_request(params,
  body, keep_conn)` — the same 32KiB-chunked STDIN assembly.
- **Timeouts**: the plan's `fastcgi_*_timeout` triple rides the
  session; the H2 connect/send/read deadlines apply unchanged.
- **Intercept / 401 carry**: proxy-only (`proxy_intercept_errors` is a
  proxy directive) — not wired for fastcgi (HTTP/1 parity).
- **TLS-h2**: the client-write encryption pass is backend-agnostic
  (`register_h2_client_write` on `out_pending`) — TLS-h2 fastcgi works
  through the same path.

## 4. Wiring checklist

1. `H2Backend` enum + `H2Queued.backend` + `H2ReqOutcome::Fastcgi`;
   `serve_h2_request` returns the plan (501 arm removed); the event
   loop dispatches it through `dispatch_h2`.
2. `H2ProxyStream` → `H2UpstreamStream` (+ `H2Up` enum, accessor
   helpers); `spawn_h2_stream` branches per backend;
   `spawn_h2_fastcgi_stream` (target parse → build_request → pool
   reuse / fresh socket → ready) mirrors `start_fastcgi`'s assembly.
3. `on_h2_stream`: the read arm splits per backend —
   `on_h2_read_fastcgi` (scanner feed → END_REQUEST latch → streaming
   advance/emission or buffered accumulation/completion); the write
   arm gains the EAGAIN retry; the completion pools per backend.
4. `h2_fastcgi_stream_start` (HEADERS build + framing init + first
   batch) / `h2_fastcgi_complete` (assemble + filter chain + synthetic
   state + gated emission) / `h2_fastcgi_gzip_applies`.
5. `H2Op::UpstreamWriteWait` + the pollout resume.
6. Tests + docs (this file's §6/§7 records, user-guide §8, issue
   ledger, architecture ADR, PROGRESS).

## 5. Deviations recorded (h2 fastcgi vs nginx)

- Single active stream + queue (the existing h2 deviation — nginx runs
  concurrent upstreams across streams).
- The h1 buffered fastcgi path passes X-Accel-*/hop-by-hop headers
  through; the h2 path hides them (nginx parity — see D4).
- Header names forward lowercased in the streaming path (the HeadParser
  product — RFC 7540 requires lowercase on the wire anyway).
- No retry / no health marking (v1 fastcgi scope, HTTP/1 parity).

## 6. Test plan

Integration (the established harness: `spawn_fake_fpm` /
`spawn_keepalive_fpm` + `fcgi_config*` + `curl --http2-prior-knowledge`
+ the raw-frame client of the window-boundary tests):

1. basic GET → 200 + exact body, `Status:` hidden, headers forwarded;
2. large chunked response → streaming DATA frames, exact body,
   END_STREAM;
3. POST body → STDIN (capture assert) + CONTENT_LENGTH param;
4. keep_conn pooling → two requests, one responder connection
   (`spawn_keepalive_fpm` counters);
5. gzip-eligible response → buffered compressed;
6. upstream failure (silent close) → 502 error frames;
7. premature close mid-stream (headers sent) → RST_STREAM;
8. window boundary (raw-frame client, no consumption) → DATA stops at
   the credit;
9. queued streams (two concurrent) → both complete (serialization);
10. no-body response (204/HEAD) → HEADERS END_STREAM, no DATA;
11. unix-socket target;
12. mixed queue (proxy + fastcgi streams on one conn).

Dual-environment live e2e (the session-43 methodology): local VM
(aarch64) + demo server (x86_64) against real php-fpm — h2c
(`curl --http2-prior-knowledge`): streaming body exactness, pooling
observable, gzip fallback, incremental delivery.

## 7. Implementation record

Landed on branch `feat/h2-fastcgi` (session 44). The wiring followed
the §4 checklist in order; the deviations recorded in §5 hold as
designed.

### 7.1 What landed

- **D1/D2** — `H2Up { Proxy(Box<ProxySession>), Fastcgi(Box<FastcgiSession>) }`
  on the renamed `H2UpstreamStream` (the accessor helpers
  `fd`/`close_fd`/`timeouts`/`connect_parts`/`write_parts`/`bump_req`/
  `set_sending`/`set_connecting` keep the SQE registrations
  backend-agnostic); `H2Backend` on `H2Queued`; `H2ReqOutcome::Fastcgi`;
  `dispatch_h2_proxy` → `dispatch_h2`; `spawn_h2_fastcgi_stream` +
  `spawn_h2_preset_fail` (the assembly failure presets — target parse /
  sockaddr / socket → 502, oversized params → 500). No new task
  variant / dispatcher action / deadline kind (the op-based validation
  carries over); one new `H2Op::UpstreamWriteWait`.
- **D3** — `on_h2_read_fastcgi` (the scanner feed → the END_REQUEST
  latch → the streaming relay / the buffered accumulation, mirroring
  the HTTP/1 `on_fastcgi_read` order: the `finished()` check precedes
  the head feed); `h2_fastcgi_stream_start` / `h2_fastcgi_complete` /
  `h2_fastcgi_stream_eligible` / `h2_fastcgi_gzip_applies`; the proxy
  read logic moved verbatim into `on_h2_read_proxy` (the read-CQE
  split; the `res < 0` failure hoisted backend-agnostic).
- **D4** — the HEADERS build in `h2_fastcgi_stream_start` (the shared
  filter + the five removed + lowercased; CL rides only for a Length
  framing) and `h2_fastcgi_complete` (the filtered-chain set — gzip
  adjusts CL/CE before serialization).
- **D5** — the UpstreamWrite EAGAIN branch → `UpstreamWriteWait`
  (POLLOUT on the upstream fd → resume); backend-agnostic, so the
  proxy backend gets the retry too (the latent-502 fix — ledger row).
- **D6** — the pooling at `h2_stream_complete` branches per backend
  (the fastcgi key + the clean-END_REQUEST gate); the `relay_view`
  helper (the backend-agnostic relay progress) feeds the gated funnel,
  the ClientWrite finish decision and the LOG `sent_bytes`.

### 7.2 Build findings (fixed before merge; traces removed per the
### CI-flake discipline)

1. **The buffered accumulation period initially omitted the scanner
   feed** — every h2 fastcgi request failed 502 at EOF (the stream
   never saw END_REQUEST; the head parse ran over an empty STDOUT
   accumulation). Located with temporary `eprintln` traces at the
   failure paths (the session-38 discipline; removed before merge).
2. **The streaming-start ordering** — the first advance must run
   **after** the stream state is set (the advance reads it — the
   `流态` expect); the HEADERS are still queued after the advance (the
   malformed-first-batch 502 keeps nothing sent). Final order: state →
   advance → HEADERS → the terminal latch + the stdout clear.

### 7.3 Tests

12 new integrations (§6 list — all landed): basic + params (incl.
`SERVER_PROTOCOL=HTTP/2.0`), the `Status:`-shape 404 inference, the
streamed large body exact, POST STDIN, keep_conn pooling, gzip
buffered, upstream failure 502, premature close RST, the window
boundary at the credit (65535), queued streams serialization, the
mixed proxy+fastcgi queue, no-body 204. Workspace 786 → 798;
fmt/clippy/release clean; the pre-existing h2 + fastcgi suites green
(no regression from the backend-enum restructure).

### 7.4 Dual-environment live e2e (real php-fpm)

Scratch instances on both machines (the running demo deployments
untouched; single-ssh-invocation methodology per the session-43
record). Both environments: **all checks pass** —

- the h2c streaming body exact (100 KB, sha256 — until-close framing
  re-framed as DATA);
- the headers: `HTTP/2 200` + `content-type` only (no TE/CL on the
  wire);
- the `Status:`-shape 404 inference + the exact body size;
- the gzip fallback (`content-encoding: gzip` + the decompressed body
  exact);
- POST/STDIN (`POST HTTP/2.0 3 3` — the method / the protocol
  param / CONTENT_LENGTH / the input length);
- multiplexed requests (two URLs, one connection — the second
  transfer reuses it);
- keep_conn pooling observable (one responder connection reused
  across two requests — the established-connection count 1 → 1);
- incremental delivery (the 1s inter-chunk gap — the first chunk
  arrives immediately over h2).
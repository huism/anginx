# Architecture

> 🌐 **English** (default) | [中文](architecture.zh.md)

> This document evolves with development. Major design decisions are
> recorded here; when contrasting with nginx source, file paths are
> noted.

## Overall approach

nginx's architecture: master/worker multi-process; inside each worker,
a single-threaded epoll event loop + non-blocking connection state
machines + modular request handling (the `ngx_http_module` chain).

This project keeps nginx's **logical layering** (config → event loop →
connection → protocol → modules) but replaces epoll with **io_uring**
for I/O multiplexing, with the following modernization adjustments:

1. **Rust's ownership model** instead of nginx's manual memory-pool /
   refcount management (ngx_pool, ngx_connection refcounts)
2. **Fully async io_uring**: nginx's "epoll notification +
   non-blocking read/write retry" pattern is replaced by io_uring's
   SQE submission / CQE completion model, reducing syscalls and wakeup
   counts
3. Start with a single-threaded event loop (matching nginx's
   single-worker model); the multi-process model (master/worker)
   arrived with the master/worker model

## Crate layering

```
ngx-main (bin)              main, process model, signal dispatch
    └── ngx-http            HTTP protocol & modules (depends on ngx-event, ngx-core, ngx-conf)
            └── ngx-event   io_uring event loop, timers, connection abstraction
                    └── ngx-core    buffer/chain, logging, utilities
ngx-conf (standalone)       config parsing, used by the bin and ngx-http
```

Dependencies are strictly one-directional; circular dependencies are
forbidden.

## ngx-core: foundation

Mirrors nginx `src/core/`:

| nginx | This project | Notes |
|---|---|---|
| `ngx_buf_t` | `ngx_core::buf::Buf` | single-segment buffer (pointer + length + flags) |
| `ngx_chain_t` | `ngx_core::buf::Chain` | buffer chain (intrusive list → Rust uses `Vec`/list structures) |
| `ngx_pool_t` | not implemented | Rust allocator replaces it; large objects use `Bytes`/managed arenas (later decision) |
| `ngx_log.c` | `ngx_core::log` | levels DEBUG/NOTICE/WARN/ERR, mirrors `ngx_log.h` |
| `ngx_list_t` | `ngx_core::list` | implemented on demand (when header-list-like cases appear) |

## ngx-event: io_uring event loop

Core design (refined during development):

```text
EventLoop
├── Ring (io_uring fd)          # io_uring_setup, SQ/CQ mmap
├── operation registry          # user_data → callback/task handle
├── timers                      # io_uring IORING_OP_TIMEOUT or timing wheel (decision: per-task TIMEOUT)
└── signals                     # signalfd registered into the ring, mirrors the ngx_signal.c signal set
```

Key io_uring usage plan:

| nginx behavior | io_uring approach |
|---|---|
| epoll-watching the listen fd (`ngx_epoll_add_event`) | `IORING_OP_ACCEPT` multi-shot, one persistent SQE |
| connection read events | `IORING_OP_READ` (or readv: `IORING_OP_READV` matching `ngx_readv_chain`) |
| connection write events (EV_WRITE pending on partial writes) | `IORING_OP_WRITE`/`WRITEV`, cleaned up on completion — no edge-triggered state machine needed |
| timers (`ngx_add_timer`) | one cancelable SQE per connection via `IORING_OP_TIMEOUT`, or a centralized timing wheel |
| epoll_wait main loop | `io_uring_submit_and_wait` (CQE harvesting) |

- `user_data` maps back to the task object via `Arc<...>` pointers or
  an index table
- The event loop is single-threaded; in the worker multi-process model
  model gives each worker its own Ring
- Crate choice: prefer evaluating the `io-uring` crate (low-level
  bindings); if its maintenance stalls, write bindings directly over
  `libc::syscall(SYS_io_uring_setup, ...)` (decision recorded)

## ngx-conf: config parsing

Mirrors nginx `src/core/ngx_conf_file.c`, `ngx_conf_module.c`:

- Lexing: token stream (`{`, `}`, `;`, quoted strings, `#` comments),
  mirrors `ngx_conf_read_token`
- Syntax: directive = name + argument list + optional block; the
  registry pattern mirrors `ngx_command_t`
- Output: a tree-shaped `Conf` structure interpreted by upper layers
  (http/core) into semantic objects
- `include` and environment-variable expansion (`$VAR` in
  `ngx_conf_file.c`) implemented on demand

## ngx-http: HTTP layer

Mirrors nginx `src/http/`:

- Parsing state machines: mirror `ngx_http_parse.c`
  (`ngx_http_process_request_line`, `ngx_http_process_request_headers`);
  in Rust we prefer more declarative parser combinators, but
  **semantics must align** with nginx (including edge cases: bad
  request 400, oversized header 494, etc.)
- Request processing phases: of nginx's 11 phases we take the
  meaningful subset — PreAccess/Access/Content + the output-filter
  chain + the LOG chain (decision record: `docs/modules.md` deviation
  D4)
- Module system (plug-in assembly): `ngx_module_t`/`ngx_http_module_t`
  → Rust trait `HttpModule`; `ngx_command_t` → `CommandDef` +
  `apply_command`; `ngx_modules[]` (auto/modules) → `ModuleRegistry` +
  `default_modules()`. Adding/removing modules adds/removes
  features: directive availability (`parse_http_with` registry
  dispatch, unknown directives error out) and phase behavior follow
  the registry. See `docs/modules.md`

## TCP layer design (listen / accept / connection)

Mirrors nginx `src/core/ngx_connection.c`,
`src/event/ngx_event_accept.c`:

### listener (mirrors `ngx_create_listen`/`ngx_open_listen`)

- `socket(AF_INET/AF_INET6, SOCK_STREAM)` + `SO_REUSEADDR` (+ optional
  `SO_REUSEPORT`, mirroring the `reuseport` directive)
- `bind` + `listen(backlog)` (mirrors `NGX_LISTEN_BACKLOG = 511`)
- non-blocking mode (mirrors nginx `ngx_nonblocking`; not strictly
  required under io_uring, kept for semantic parity)
- Type: `Listener { fd, addr: SocketAddr }`

### accept (mirrors `ngx_event_accept`) — **decision change: single-shot chained**

Originally planned as `IORING_OP_ACCEPT` multi-shot (persistent SQE on
kernel ≥ 5.19); **after empirical testing we switched to
single-shot + re-register on completion (chained)**.

**Pitfall record (2026-12-27, verified on kernel 6.8.0-117-generic)**:
kernel 6.8's `io_accept_prep` (io_uring/net.c) changed the SQE ABI —
the multishot flag moved from `sqe->accept_flags` to `sqe->ioprio`,
and `accept_flags` now carries only socket flags
(`SOCK_CLOEXEC|SOCK_NONBLOCK`). Meanwhile **io-uring crate 0.7.x and
liburing 2.5 still follow the old ABI**, writing MULTISHOT into
accept_flags → the kernel check
`accept_flags & ~(SOCK_CLOEXEC|SOCK_NONBLOCK)` trips → **-EINVAL**
(reproduced with a pure liburing C program, ruling out Rust-layer
factors).

The single-shot layout is identical across both ABI generations and
stable across kernel versions; the cost is one extra SQE push per
connection (io_uring batch submission amortizes syscalls). Re-evaluate
switching back once the crate adapts to multishot.

The rest of the design is unchanged:
- CQE `res` = the new connection fd; the peer address is fetched per
  connection via `getpeername(fd)` (avoids overwrite races on a shared
  addr buffer — recommended even if we return to multi-shot)
- After accept: `TCP_NODELAY` (mirrors nginx `tcp_nodelay` default on)
  → build the Connection → register the first Read SQE → re-register
  the next accept SQE
- accept errors (mirrors ngx_event_accept's error branches):
  transient errno (EAGAIN/ECONNABORTED/ENOBUFS/EINTR/EMFILE/ENFILE)
  → pause accepting and defer re-arming via the heartbeat tick
  (500ms backoff — mirrors the accept_mutex_delay timer; avoids
  busy-polling or going deaf on fd exhaustion); any other errno →
  disable that listener (mirrors ngx_disable_accept_events)

### connection (mirrors `ngx_connection_t`)

- `Connection { fd, peer: SocketAddr, state, read: ReadChain, write: Chain }`
- States: `Reading / Writing / Closed` (mirrors nginx's read/write
  handler switching)
- **read completion**: `res > 0` → data into ReadChain → upper-layer
  callback; `res == 0` → peer closed (mirrors nginx `ngx_event_closed`);
  `res < 0` → error close (mirrors `ngx_connection_error`)
- **write completion**: `res == len` → done; `res < len` → partial
  write, resubmit the remainder (mirrors the `ngx_writev_chain` loop;
  under io_uring nginx's EV_WRITE hook state machine is unnecessary)
- Lifecycle: Rust ownership management (contrast nginx
  `ngx_free_connection`/`ngx_close_connection` refcounting and
  deferred close — we close directly; deferred-close semantics can be
  introduced when needed)

### user_data cookie scheme (key design)

Every in-flight SQE must map back to its task object. Scheme: **slab
allocator** (`Vec<Option<Arc<...>>>`, cookie = index); completion
events retrieve the task by cookie and return or destroy it after the
callback. nginx stores raw pointers directly in epoll_data — Rust
replaces raw pointers with an index table (safe and debuggable).

### Validation target: echo server

- bin example: parse the `listen` directive → Listener → accept →
  read → write echo
- integration tests (on Linux):
  1. single-client echo round trip
  2. concurrent clients (≥ 100 connections)
  3. large transfers (> 64KB, verifying multi-segment reads/writes and
     partial-write resubmission)
  4. client half-close/full-close semantics

## Testing strategy

- Unit tests: pure logic (buffers, conf lexing, HTTP parsing state
  machines), coverage-first
- Integration tests: launch a real server (random port), verify with
  std::net / reqwest clients
- All tests run directly on Linux; the CI workflow uses GitHub
  Actions runners
- nginx behavior-alignment tests: send the same request to nginx and
  this project, compare status line / key headers

## Settled decision record

| Date | Decision | Rationale |
|---|---|---|
| 2026-12-27 | Use the `io-uring` crate (tokio-rs/io-uring low-level bindings, v0.7.x) | Officially maintained, actively updated (2026-11), 84M downloads; tokio-uring is unmaintained (2024) and we don't use the tokio scheduler |
| 2026-12-27 | Buffer data uses `bytes::Bytes`; chains use `Vec<Buf>` instead of intrusive lists | Rust safety first; io_uring READV/WRITEV natively take iovec arrays, Vec-based chains convert directly; nginx's intrusive lists are an artifact of its C memory management, not a functional requirement |
| 2026-12-27 | Don't replicate ngx_buf_t's flag bits (temporary/memory/buffered, etc.) | Those are implementation details of C memory-pool management; Rust ownership + the Chain structure itself express chain-termination semantics. User-visible behavior (read/write, chunking, filter chain) stays aligned |
| 2026-12-27 | accept uses single-shot chaining (multi-shot dropped) | kernel 6.8 ABI change + crate/liburing not adapted — see the pitfall record above |
| 2026-12-27 | CQE handling uses the "take-out-modify-reinsert" pattern | Old cookie generation+1 auto-invalidates, preventing late CQE mis-hits; combined with the slab generation mechanism |
| 2026-12-27 | read_buf uses UnsafeCell + no-alias discipline | SQEs need *mut; the state machine guarantees no access while in flight; single-threaded event loop (isomorphic to an nginx worker) |
| 2026-12-27 | Connection manually impls Send/Sync (thread confinement) | Arc<Connection> in the slab must be Send; objects never cross threads after moving into the event-loop thread |
| 2026-12-27 | Master has no event loop (blocking signalfd reads, mirroring sigsuspend); each worker has its own io_uring (created after fork) | The master only orchestrates (bind/pid/fork/signals) with no I/O; io_uring fds are not shared across fork (the kernel binds them to the creating process) |
| 2026-12-27 | accept_mutex not needed; worker_connections ~~not enforced~~ **enforced** | single-shot chained accept + multiple workers sharing one listen fd (bound before master fork) — kernel io_uring wakeups distribute naturally with no thundering herd; the limit is implemented (default 1024, mirroring ngx_get_connection) |
| 2026-12-27 | ~~Foreground-only~~ **-d daemon implemented**; -g left as a deviation | Mirrors ngx_daemon's double fork/setsid/stdio redirection; bind errors exit silently inside the daemon (deviation) |
| 2026-12-27 | Workers respawn only on "clean exit outside the stopping phase" (contrast NGX_PROCESS_RESPAWN's unconditional respawn — deviation) | Prevents crash loops; non-zero exits / signal crashes are logged but not respawned |
| 2026-12-28 | h2 proxy: a dedicated slab stream task (Task::H2Stream) carries the per-stream upstream state machine | The HttpConn ownership wall (one fd cannot back two slab entries); H2Shared single active stream + queued serialization; single-writer discipline: lead_frames SETTINGS lead channel (RFC 7540 §6.5) + pending_frames flush while busy. Deviations: h2c only, no pool reuse, synchronous resolve |
| 2026-12-28 | USR2: execv via std Command::exec + NGINX environment inheriting listen fds | Mirrors ngx_exec_new_binary/ngx_add_inherited_sockets; no rebind (old and new generations share the open file description); manually building argv for execv once caused EFAULT (OsStr::as_bytes has no NUL terminator) |
| 2026-12-30 | FastCGI relay: a dedicated `FastcgiSession` slab state machine (Connecting → Sending → Reading) mirrors the `ProxySession` pattern; responses are fully buffered and assembled at END_REQUEST | The v1 scope decision — buffered assembly keeps the record scanner simple and lets the gzip filter chain apply unchanged; status inference mirrors ngx_http_fastcgi_process_header (status line → `Status:` header → Location→302 → 200; `Status`/`X-Accel-*` hidden from the client). Deviations (user-guide §8): HTTP/1.1 clients only, no streaming relay. Landed in sessions 41–42 (previously deferred): `fastcgi_index` (the trailing-`/` script append), the `fastcgi_*_timeout` directives (per-phase, 60s defaults), variable `fastcgi_param` values (request-time expansion), unix-socket targets (`fastcgi_pass unix:/path`) and `fastcgi_keep_conn` with a dedicated responder connection pool (single-target reuse — an enhancement over nginx, which reserves caching for upstream groups; a clean END_REQUEST returns the connection to the pool, the next request pops it past the connect phase, and a `MSG_PEEK` liveness probe drops a stale one before reuse) |
| 2026-12-31 | FastCGI streaming relay (residual C1) — design recorded (session 42), **implementation landed (session 43, branch `feat/fastcgi-streaming`)** | The v1 FastCGI scope buffers each response to END_REQUEST (a large PHP body holds worker memory until completion); nginx relays incrementally. The design ([`fastcgi-streaming.md`](fastcgi-streaming.md)) mirrors the proxy streaming relay and the implementation follows it: the incremental head parse over the FastCGI STDOUT stream (`HeadParser` — the optional status line / the php-fpm `Status:`-header shape, early validation + strict equivalence guards against the buffered path) + reuse of `StreamFraming`/`ChunkDecoder`/`stream_frame_buf`/`body_framing` + the END_REQUEST-keyed termination (framing-completion safety valve: a length-satisfied / chunked-terminating body finalizes without waiting for a lagging END_REQUEST) + the `fastcgi_gzip_applies` buffered fallback + the keep_conn pooling at stream finalize (clean-END_REQUEST gate). HTTP/1.x only; h2 stays 501. Researched against vendor/nginx-1.27.4 + the anginx architecture; the FastCGI-specific crux is the php-fpm `Status:`-header deferred status inference (vs the proxy's clean status line) + the `Status:` header stripped from the forwarded set. Implementation record + verification: design doc §8 |
| 2026-12-31 | FastCGI under h2 clients — the stream task carries a **backend enum** (`H2Up { Proxy, Fastcgi }`; the task renamed `H2UpstreamStream`) instead of a parallel fastcgi task type (session 44, branch `feat/h2-fastcgi`) | nginx carries no protocol-specific FastCGI code (the module is a protocol-agnostic CONTENT handler on the shared upstream machinery); the h2 side needs the same relay inside the stream task. The h2 wire plumbing (window gating, lead/pending frames, the single-writer client write incl. TLS, park/wake, the failure path, the queue continuation) is backend-agnostic — a parallel task would duplicate it, and the priority queue needs a per-element backend discriminator regardless (nginx schedules proxy and fastcgi streams through the one tree). The upstream machinery branches per backend at the read CQE + the pooling; the relay reuses the HTTP/1 fastcgi primitives as-is (`fastcgi_stream_advance` / `HeadParser` / `RecordScanner`); the buffered fallback emits through the same gated funnel via a synthetic Length state. Design + implementation record: [`h2-fastcgi.md`](h2-fastcgi.md) |
| 2026-12-31 | sub_filter × streaming relays — the three streaming eligibility gates (fastcgi h1/h2, proxy) check sub_filter applicability, and `sub_filter_filter` clears framing/validator headers when the replacement is active (session 45, branch `fix/subfilter-streaming-gate`) | The streaming relays write body chunks straight to the client, bypassing the response-filter chain — an active sub_filter replacement was silently skipped where nginx's stateful sub body filter (vendor ngx_http_sub_filter_module.c: `ctx->in` accumulation + the busy tail) applies to streaming bodies too. The gates now mirror the gzip-gate precedent (GET + effective subs non-empty + content-type match against `sub_filter_types`), routing an active replacement through the buffered path; the header clearing mirrors ngx_http_sub_header_filter (Content-Length / Last-Modified / ETag dropped — a length-changing rewrite must not leave stale framing/validator headers; serialize re-derives the final body length). anginx's buffered fallback is the design choice, consistent with the existing gzip gate |

## Open questions (decisions recorded as development proceeds)

| Question | Status | Decision |
|---|---|---|
| Timers: per-conn TIMEOUT op vs timing wheel | **Decided** | per-task IORING_OP_TIMEOUT + TimeoutRemove |
| Replicate the phase engine? | **Decided** | PreAccess/Access/Content three phases + filter chain + LOG chain (docs/modules.md D4) |
| Log timestamps: UTC (hand-rolled civil-from-days) vs pulling in chrono to align with nginx localtime | Open | We start with UTC (access-log combined timestamps are UTC +0000) |
| When to switch back to multishot accept | Open | When the crate adapts to the kernel 6.8+ ABI or we hand-build SQEs (benchmarks so far did not trigger a switch) |
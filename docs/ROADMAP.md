# Development roadmap

> 🌐 **English** (default) | [中文](ROADMAP.zh.md)

> Overall strategy: bottom-up — first get the "event loop → TCP →
> HTTP" backbone working, then replicate nginx features layer by
> layer. At each milestone exit: complete tests, updated docs, git
> commit.

## M0 Environment & skeleton ✅ (completed 2026-12-27)

- [x] Survey the environment, settle the tech stack (Rust + io_uring + Linux)
- [x] Initialize the git repository
- [x] Download the nginx reference source (vendor/nginx-1.27.4)
- [x] Establish the documentation system (CLAUDE.md / ROADMAP / PROGRESS / architecture / development)
- [x] Linux environment installation & initialization (kernel 6.8.0 ≥ 5.10 ✓, rustup 1.101.0, io_uring probe passed)
- [x] cargo workspace skeleton; `cargo build`/`cargo test` pass on Linux
- [x] Dev-assistant scripts available (historical artifacts, now untracked; tracked scripts all run directly on Linux)

## M1 Core infrastructure ✅ (Linux-verified 2026-12-27, all 74 tests passed)

Against nginx `src/core/` + `src/event/`:

- [x] **buffer/chain**: `ngx-core::buf` (Buf/WritableBuf/Chain/ReadChain;
      decision: Bytes + Vec chains, C flag bits not replicated — architecture.md)
- [x] **logging**: `ngx-core::log` (levels mirror ngx_log.h, format
      mirrors ngx_log_error, macros)
- [x] **slab**: `ngx-core::slab` (cookie object table: index +
      generation, replacing nginx's raw epoll_data pointer storage)
- [x] **io_uring event loop**: `ngx-event::ring` (EventLoop:
      push/flush/wait/CQE dispatch; push is an unsafe fn, the safety
      contract is documented) — Linux-verified
- [x] **timers**: `ngx-event::timer` (decision: per-task
      IORING_OP_TIMEOUT + TimeoutRemove, mirroring
      ngx_add_timer/ngx_del_timer; expiry res=-ETIME, cancel
      -ECANCELED) — Linux-verified
- [x] **signal handling**: `ngx-event::signal` (decision: signalfd
      replaces nginx's signal pipe; master/worker signal sets mirror
      ngx_signal.c) — Linux-verified
- [x] **config parsing**: `ngx-conf` (lexing mirrors ngx_conf_read_token
      + Directive tree parsing); main program `-t/-c/-v/-V/-h` done;
      directive semantics dispatch (worker_processes/events/http) moved
      to M2/M3
- [x] Unit tests: 74 passed on Linux (core 17 + conf 21 + event 16 + bin 20)

## M2 TCP layer ✅ (Linux-verified 2026-12-27, all 79 tests passed)

- [x] listen socket creation (`ngx-event::listener`: SO_REUSEADDR/
      backlog=511/non-blocking, mirrors ngx_open_listen; Linux-verified)
- [x] io_uring accept (**decision change: single-shot chained** — the
      kernel 6.8 ABI change made the crate/liburing multi-shot layout
      EINVAL, proven with pure liburing C; pitfall recorded in
      architecture.md; flow mirrors ngx_event_accept)
- [x] connection lifecycle management: async read/write I/O
      (`ngx-event::echo::Connection`, mirroring ngx_connection_t /
      ngx_readv_chain / ngx_writev_chain semantics;
      take-out-modify-reinsert + slab generation invalidation)
- [x] TCP echo server example + integration tests (single client /
      multi-round keepalive on one connection / 50 concurrent / 256KB
      large transfer / slab slot reuse, all 5 tests passed)

## M3 HTTP/1.1 basics ✅ (completed 2026-12-27, Linux-verified, 180 tests passed)

Against nginx `src/http/ngx_http_request.c`:

- [x] request parsing: request line, headers (mirrors the
      `ngx_http_parse.c` state-machine approach; incremental across
      arbitrary byte boundaries; 0.9 has no header phase)
- [x] response construction: status line, common headers,
      Content-Length, built-in error pages
- [x] keepalive connection reuse (Connection header decisions + the
      force-close status-code set)
- [ ] chunked transfer encoding (send/receive) → **moved to M4/M5**
      (M3: chunked requests → 501; the send side lands with
      range/gzip)
- [x] static file serving: `root`, `index` (mirrors
      `ngx_http_static_module.c`; synchronous reads, io_uring async
      reads moved to M4)
- [x] virtual hosts: `server` / `server_name` / `listen` (M3
      simplification: exact-match preference + first-server default;
      **full server_name semantics and multi-listener are both
      done — long-term backlog batch**: wildcard/regex/precedence/
      parse-time validation; listen address array (shared sockets on
      one address + per-listener default server))
- [x] location matching (M3: prefix longest-first only;
      exact/wildcard/regex + radix tree moved to M4)
- [x] error semantics: 400/405/414/501/505 + URI normalization 400
      (research doc section 3)
- [x] integration tests: 200/404/405/400/501/505, HEAD, keepalive,
      Connection: close, HTTP/0.9, fragmented requests, path
      traversal, multi-connection rotation (15 tests)

## M4 Advanced HTTP features ✅ (completed 2026-12-27, full Linux test suite passed)

- [x] request body read/discard (CL body phase + consumed offset
      distinguishing header/body)
- [x] client_max_body_size (three-level inheritance, default 1m, k/m
      suffixes; over limit → 413)
- [x] access log (`access_log` directive, combined format, 4k
      buffered writes)
- [x] range requests (single range 206/416; multi-range
      multipart/byteranges **completed — session 8**: boundary
      segmentation byte-level against ngx_http_range_multipart_header/
      body; deviations: body materialized instead of in-file
      segmentation, max_ranges directive not implemented)
- [x] ETag / Last-Modified / 304 (full conditional-request group:
      IMS/INM/IM/IUS)
- [x] gzip (flate2; gzip/gzip_types/min_length/comp_level/gzip_vary
      directive group, three-level merge; **gzip_vary completed —
      long-term backlog batch**; types are exact hash matches —
      against nginx ngx_http_test_content_type, wildcards are not an
      nginx feature)
- [x] autoindex (simplified listing), alias (prefix replacement),
      try_files ($uri/$uri/ =CODE /uri fallback; @name **completed —
      long-term backlog batch**: error_page/try_files internal
      redirects)
- [x] error pages (`error_page`: internal page / status override /
      external redirect; three-level inheritance)
- [x] **milestone exit: CI workflow written (.github/workflows/ci.yml,
      ubuntu-latest x86_64 dual-arch verification); activates once the
      repo is pushed to GitHub (awaiting user remote configuration)**
- [ ] **moved to M5**: chunked send (with proxy streaming responses),
      io_uring async file reads (designed with the proxy streaming
      architecture), pipelining, full location matching (radix
      tree/regex, evaluated with M7 HTTP/2 needs)

## M5 Reverse proxy & upstream ✅ (completed 2026-12-27, full Linux test suite passed)

Against `src/http/modules/ngx_http_proxy_module.c`,
`ngx_http_upstream*.c`:

- [x] proxy_pass: request forwarding, response relay (M5.1 buffered
      relay; streaming **completed — sessions 6/7**: CL/chunked/
      UntilClose + io_uring async file reads)
- [x] upstream block: server list, load balancing (M5.2
      round-robin; weighted scheduling **completed — session 6**:
      rr_pick faithfully ports weighted round-robin)
- [x] timeout directives (M5.4 proxy_connect/read/send_timeout →
      504; proxy_buffer moved to M9 with the streaming architecture)
- [x] keepalive to upstream (M5.5 idle connection pool; dead-
      connection retry **completed — session 8**: against
      test_next/next cached retry — error/timeout before response
      headers switches peer reconnect, budget = group server count +
      cached increment)
- [x] chunked receive (request bodies) (M5.3 fully buffered decode)
- [x] integration tests: in-test TCP backends verifying proxy
      semantics (e2e ×14: forwarding/header replacement/chunked/
      UntilClose/HEAD/502/prefix replacement/inheritance/rotation/
      timeouts/keepalive)
- [ ] **moved to M9 (performance phase)**: the streaming trio —
      io_uring async file read/write, streaming proxy relay, chunked
      send (no functional gap under the buffered architecture:
      responses always CL-framed, static reads synchronous);
      pipelining; full location matching

## M6 TLS ✅ (29baef3)

- [x] HTTPS: rustls integration (`listen 443 ssl`, ssl_certificate/
      ssl_certificate_key directives; io_uring non-blocking handshake
      state machine)
- [x] SNI virtual hosts — **completed (session 6)**: exact +
      first-label wildcard + default fallback (mirrors
      ngx_http_ssl_module; regex server_name left as a deviation)
- [x] HTTP/1.1 over TLS integration tests (rcgen self-signed + rustls
      client ×2)

## M7 HTTP/2 ✅ (230edaf frame layer/state machine + ad883ee integration)

- [x] h2 frame layer (against nginx `src/http/v2/`): frame parsing,
      stream management (HEADERS/CONTINUATION/DATA accumulation,
      stream completion detection, RST/GOAWAY)
- [x] multiplexing (e2e: two requests on one connection), header
      compression (**self-contained HPACK**: static table mirrors
      ngx_http_v2_table.c; the hpack 0.3 crate encoder is not
      interoperable and was dropped, Huffman decoding reuses its
      public HuffmanDecoder)
- [x] coexistence with HTTP/1.1: h2c prior-knowledge detection + TLS
      ALPN h2 (curl --http2-prior-knowledge / --http2 e2e ×4)
- [x] proxy_pass under h2 — **h2c scoped completed (session 7)**:
      dedicated stream task + single active stream queueing (TLS-h2 →
      501 deviation); send-side flow control — **completed (session
      6)**; PRIORITY scheduling — **scoped completed (session 8)**:
      serial queue dependency/weight ordering

## M8 Process model & operations ✅ (ef00128)

Against `src/os/unix/ngx_process_cycle.c`, `src/core/nginx.c`:

- [x] master/worker fork model (master binds listen/pid/fork/signals;
      worker inherits fds + own io_uring; daemon mode **-d completed
      (session 6)**: mirrors ngx_daemon double fork/setsid/stdio; `-g`
      global directives **completed (session 8)**: mirrors
      ngx_conf_param in-memory string parsing + reload reuse)
- [x] signal control: `reload` (HUP), `reopen logs` (USR1), `quit`
      (QUIT), `stop` (TERM) + the `-s` option (mirrors
      ngx_signal_process); USR2 binary upgrade / WINCH noaccept —
      **both completed (sessions 6/7)** (WINCH: noaccept broadcast;
      USR2: execv + listen fd inheritance + .oldbin yield)
- [x] pid file (pid directive + write/remove/`-s` read), smooth
      restart (HUP: new-generation fork + 100ms + old-generation
      graceful exit; listen reuse/rebind; pid path change creates new
      / removes old — mirrors ngx_init_cycle)
- [x] worker_connections, accept_mutex — **decision record**:
      worker_connections **enforced (session 6**, default 1024,
      mirrors ngx_get_connection) / accept_mutex not needed
      (single-shot chained accept + multiple workers sharing one
      listen fd — kernel io_uring wakeups distribute naturally, no
      thundering-herd semantics)

## M9 Quality & performance ✅

- [x] CI completion: lint (clippy -D warnings), tests, build artifact
      (release step — scripts/ci.sh five steps + workflow mirror;
      77054d2)
- [x] benchmarks: comparison with nginx 1.27.4 — ab load test (wrk/
      wrk2 blocked by the external-repo build security policy, the
      official-repo ab substituted and recorded); same-machine loopback
      84%–98% throughput (M9-era figures — superseded by the
      session-22 measurement, current ratios in the report's
      session-22 section); report docs/benchmarks/m9-report.md
      (a3fbea6)
- [x] documentation: user manual docs/user-guide.md (directive
      reference / ops / deviation table; 5cae1bf); developer docs =
      architecture.md/PROGRESS in sync
- [x] extra features: TLS close_notify (5318676), location
      exact/^~/regex matching (39467bd), HTTP/1.1 pipelining (8044c36)
- [x] items formerly moved to the long-term backlog — **all completed
      in sessions 6/7**: the streaming trio, h2c proxy_pass, SNI
      multi-certificates, daemon (-d), USR2, WINCH, QUIT drain,
      weighted round-robin, async DNS, h2 flow control,
      worker_connections, chunked pipelining surplus bytes —
      deviations recorded in user-guide §8

## Long-term backlog (no committed timeline)

Completed items are not listed (status: milestone notes above and
docs/PROGRESS.md). Open code/doc issues are tracked in
[`ISSUES.md`](ISSUES.md) (session 23: three open — timeout-SQE
accumulation, B/D hot-path gap, stale `listener.rs` reuseport comment;
the burst-handling plan below scopes the first one's redesign).
Remaining backlog:

- **Burst-traffic handling plan** (drafted 2026-12-29, session 23 —
  [`burst-handling.md`](burst-handling.md); implementation queued per
  user decision): P0 unified ring push-failure policy (panic/stall →
  clean exit + master respawn), P1 timeout-SQE elimination via
  heartbeat deadlines (= ISSUES open entry #1), P2 reuseport
  per-worker accept spreading (optional — revisits the documented
  shared-fd deviation), P3 defensive items
- **External dependencies** — **all closed (session 45)**: CI
  remote-ization confirmed (GitHub Actions enabled; ci.yml runs on
  every PR and every main push — run history verified incl. the
  session-44 merge); demo suite redeployed on the latest main binary
  in both environments (VM + demo server; example suites 101/101 +
  deploy smoke); benchmarks: wrk unblocked via the distro official package
  (the historical blocker was building the external git repo —
  distro packages need no such build); `scripts/bench-m9.sh` gained
  `GEN=wrk` (keep-alive-native B/D cross-validation, duration-based)
  + `ONLY=` scenario filter; ab retained as the default
  full-coverage generator (wrk2 has no distro package — wrk only)
- ~~h2 PRIORITY scheduling~~ (**scoped completed — long-term backlog
  batch**: serial queue dependency satisfaction + weight preference +
  `priority_limit` DoS throttle; residual = concurrent-frame weight
  scheduling — nginx orders output-frame AND waiting queues by
  rank/rel_weight, anginx's serialized h2 keys the waiting queue
  only, §8 h2×proxy deviation); ~~h2 stream-level
  windows~~ (**completed — long-term backlog batch**: connection/
  stream dual-layer windows + INITIAL_WINDOW_SIZE taking effect)
- ~~regex capture variables~~ (alias `$1..$9` **completed —
  long-term backlog batch**; `${name}` multi-char variable names
  remain)
- ~~multi-listener / multi-server routing~~, ~~named locations
  `@name`~~ — **completed (long-term backlog batch)**
- ~~third-party module equivalents like sub_filter, concat~~
  (**completed — long-term backlog batch**: sub_filter response body
  replacement + concat merged delivery, scoped — deviations in
  user-guide §8)
- ~~DNS resolver TTL / multi-address rotation~~ (**completed —
  long-term backlog batch**: 30s TTL cache + address-level rotation/
  failover — §8 deviation row)
- ~~structured module configuration~~ (**assessed — status quo
  kept**: typed fields + module_kv two-layer structure is optimal,
  analysis in `docs/modules.md` §4.1)
- **HTTP/3 (quiche)**: deferred — see the analysis below
  (milestone-level engineering); dynamic module loading / kqueue
  backend likewise below (won't do)

### Deferred-item analysis (assessment conclusions: honest deferrals, not incremental work)

- **Dynamic module loading** (nginx `--with-compat` + dlopen `.so`):
  **won't do**. Reasons: (1) Rust has no stable ABI — `HttpModule`
  trait objects cannot be guaranteed across dynamic library
  boundaries (symbol mangling/allocator/type layout are all
  unstable); a cdylib plugin contract does not exist at the language
  level; (2) nginx dynamic modules rest on an ABI-compatibility
  promise for core structs across versions — the Rust ecosystem has
  no such mechanism; (3) this project already provides equivalent
  capability — `ModuleRegistry` runtime assembly (adding/removing
  modules at process start changes the directive set and phase
  behavior, `docs/modules.md` §3); the only difference is "hot reload
  without restart". If scripting needs emerge later, the direction is
  an embedded interpreter (the ngx_http_lua pattern), not dlopen.
- **kqueue / macOS dev backend**: **won't do**. Reasons: (1) ngx-event
  is deeply coupled with io_uring — SQE/CQE semantics (registered
  files, timeout SQEs, multi-shot accept) are woven directly into the
  http_server/h2/master signal and connection state machines;
  abstracting a tri-state epoll/kqueue/io_uring event interface would
  be a refactor-level change to ngx-event and all its consumers (no
  counterpart to nginx's `ngx_event_module_t` abstraction layer);
  (2) low marginal value — the project workflow runs directly on
  Linux (CLAUDE.md, 2026-12-28 decision); native operation on non-
  Linux platforms is not a requirement. If needed later, the
  prerequisite work = an ngx-event event-primitive abstraction layer
  + a consumer migration checklist.
- **HTTP/3 (quiche)**: **deferred** (milestone-level engineering, not
  a backlog increment). Assessment: (1) transport — QUIC works over
  UDP datagrams (recvmsg/sendmsg + per-packet AEAD + loss/congestion
  managed by quiche), a different I/O mode from the existing io_uring
  TCP request/response state machines; ngx-event would need UDP event
  sources and packet buffer management; (2) TLS — quiche depends on
  the rustls QUIC API (key extraction / 0-RTT); QUIC support for the
  current rustls+ring combination needs prior validation (aws-lc-rs
  was excluded due to the cmake dependency, see §8 PQ row); (3)
  protocol mapping — h3 = h3 frames over quiche streams + QPACK
  (QUIC bans the HPACK dynamic table, requiring an independent QPACK
  implementation); (4) reference — nginx HTTP/3 depends on
  QUIC-capable OpenSSL/BoringSSL (quictls); the vendor snapshot
  (trimmed 1.27.4) contains no quic modules to consult. Path
  forward: minimal quiche integration validation (UDP loopback + TLS
  handshake) → ngx-event UDP event source → h3 mapping layer → h2
  conn logic reuse assessment.

## Candidate development task pool (priority analysis — organized 2026-12-28; **fully completed 2026-12-28 — P0–P3 all landed, session 14**)

> Milestones and the long-term backlog are all closed; this section
> is the candidate pool of remaining developable tasks with priority
> analysis. **Development does not start without confirmation.**

### Priority overview

| Priority | Theme | Rationale |
|---|---|---|
| **P0 quick cleanup** | small-task bundle (high certainty, low cost) | each item ≤1 day; one batch clears directive/semantics gaps with controllable test/doc sync |
| **P1 production readiness** | upstream completion + log_format + TLS completion | most-used capabilities in real deployments (retry policy / scheduling algorithms / health checks / log customization) |
| **P2 unlocks & performance** | variable-resolution layer, gzip completion, sendfile, h2 completion | medium-large; the variable layer unlocks several tasks; performance items have clear payoff but need benchmark validation |
| **P3 engineering** | packaging/installation, coverage reinforcement | non-functional gaps, scheduled as needed |
| **Re-evaluate** | HTTP/3 (quiche) | milestone-level; requires rustls+ring QUIC validation first |
| **Won't do / excluded** | dynamic module loading, kqueue, CI remote, wrk, PQ suites | conclusions in "deferred-item analysis" and established exclusions |

### P0 quick cleanup (suggested first batch)

| # | Task | nginx contrast | Size | Dependencies/notes |
|---|---|---|---|---|
| 1 | Misc semantics batch: `if_modified_since exact\|substring`, 301 Location URI escaping, autoindex table (Mtime/Size + escaping), `keepalive_timeout 0` enforcement, chunked trailer, status-line streaming parse, getopt merged short options | various modules | small (bundled) | mutually independent, individually committable |
| 2 | `resolver valid=` TTL directive (currently fixed 30s) + resolver directive group | ngx_resolver | small | — |
| 3 | `max_ranges` directive (multipart range cap) | range module | small | — |
| 4 | multiple error_log directives + `server_name default_server` flag | core/ssl | small | — |
| 5 | ngx-event echo EMFILE transient-error handling (in-code TODO) | — | small | — |
| 6 | benchmark methodology: multi-run medians + scheduling hedging (session 10 measured ±50% run-to-run variance) | — | small | script layer; provides trustworthy metrics for P2 performance items |

### P1 production readiness (suggested second batch)

| # | Task | nginx contrast | Size | Dependencies/notes |
|---|---|---|---|---|
| 7 | `proxy_next_upstream`/`_tries`/`_timeout` directive group + `max_fails`/`fail_timeout`/`down` health marking | ngx_http_upstream | medium | retry skeleton exists (PeerMeta); add directives and state machine |
| 8 | upstream scheduling algorithms: `least_conn` / `ip_hash` / `hash` / `random` | upstream algorithm modules | medium | same domain as #7, batch together |
| 9 | `log_format` custom formats (incl. timezone conversion) | ngx_http_log_module | medium | full variable version depends on P2 #10; start with fixed segments + a known-variable subset |
| 10 | TLS completion: SNI server preference, regex server_name, longest-suffix preference | ngx_http_ssl_module | small-medium | — |
| 11 | `SO_REUSEPORT` / `reuseport` directive | listener | small | — |

### P2 unlocks & performance (suggested third batch)

| # | Task | nginx contrast | Size | Dependencies/notes |
|---|---|---|---|---|
| 12 | **variable-resolution layer** (`$host`/`$uri`/`${name}` letter names, sub_filter/proxy variables) | ngx_http_variables + script engine | large | **unlocks**: after it lands, #9 full version, sub_filter `$var`, proxy_pass variable URIs all unblock |
| 13 | gzip completion: streaming file compression, `gzip_types` wildcards, 206 interaction | ngx_http_gzip_filter | medium | streaming compression must coordinate with the output filter chain (currently mutually exclusive fallback) |
| 14 | TLS-h2 proxy_pass (currently 501) + h2 upstream pool reuse + async DNS | h2c implementation extension | medium | — |
| 15 | h2 PRIORITY bandwidth allocation + priority_limit (currently rank/rel are ordering only) | ngx_http_v2 priority tree | medium | — |
| 16 | **sendfile/splice zero-copy** (io_uring splice) | — | medium | root-cause item for large-file performance; validate payoff with P0 #6 methodology |

### P3 engineering (as needed)

| # | Task | Description |
|---|---|---|
| 17 | install/packaging: install script, systemd unit, deb/rpm | currently a bare binary only |
| 18 | coverage reinforcement: master.rs fork/kill fault-injection tests (currently 92.34%, the remainder concentrates here) | test infrastructure |

### Suggested execution order

**P0 (#1–#6 as one batch) → P1 (#7+#8 same batch, #9–#11) → P2
(#12 variable layer first, then #13/#14/#15/#16) → P3**. Each batch
completion = full tests + CI + doc sync + standalone commit (existing
conventions apply).
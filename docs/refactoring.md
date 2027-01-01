# Refactoring program: nginx-mirrored module organization

> 🌐 **English** (default) | [中文](refactoring.zh.md)

> **Status: approved 2026-12-31 (session 46).** The user granted
> autonomous execution for this program — no per-step confirmation;
> present the design, save it here as the discipline, then execute
> development/testing directly. This document records the design,
> the invariants, the phase plan, and the progress log. **Read it
> before continuing any refactor work.**

## 1. Goals

User-defined (2026-12-31), with the `rust-code-review` skill
checklist as supplementary review input:

1. **nginx-mirrored organization** — module and code layout follows
   the nginx source structure (`vendor/nginx-1.27.4/`)
2. **Low coupling / high cohesion** between functional modules
3. **Avoid large files** — split along responsibility boundaries.
   Note the skill's nuance: the goal is responsibility-aligned
   files, not an arbitrary line threshold — nginx itself keeps large
   single-responsibility files (`ngx_http_core_module.c` ~7.7k
   lines); the anti-pattern is a 22k-line file mixing eight domains
4. **Rust-idiomatic** implementation wherever behavior is preserved
   (ownership/borrowing, enum state machines, type system,
   zero-cost abstractions — per the project's Rust-optimal-parity
   rule)
5. **Necessary module abstractions** that isolate real change
   boundaries — no impressionistic trait/layer additions; abstractions
   must reduce repeated change or isolate a real boundary
6. **Tests modularized alongside features** with high coverage
   (unit tests near modules, integration/e2e in `tests/`, shared
   harnesses deduplicated)

## 2. Invariants (bottom lines — never cross)

1. **No behavior change.** Observable semantics stay identical:
   error semantics, boundary values, ordering, serialization,
   concurrency behavior, public API, and hot-path cost. The existing
   workspace suite is the behavior lock; characterization tests are
   added only where a coverage gap is found (evidence-based).
2. **Research before every code change** — read the corresponding
   nginx source + web search wherever protocol semantics matter
   (project discipline #10). Record findings with evidence —
   including refuted hypotheses — in the slice's commit/PR
   description and the progress log (§8).
3. **Dual-environment verification** — phase gates run the workspace
   suite in the dev VM (colima) **and** verify the demo-server
   environment (deploy latest binary + example suite + smoke). The
   VM example suite runs at every phase boundary.
4. **Repo discipline applies** — new branch from latest main per
   change; commit format `<type>: <简述>` + trailer; commit hygiene
   (one coherent change, tidy intermediate commits before squash);
   squash-merge subjects without `(#N)`; bilingual docs synced in
   the same commit; English code comments; PR-based merge to main.

## 3. Baseline inventory (session 46 evidence)

| File | Lines | Contents | Inline tests |
|---|---|---|---|
| `ngx-http/src/http_server.rs` | 22,438 | ~1,930 lines type defs; ~8,760 lines `impl HttpServer` (150 methods); ~320 lines free helpers; ~11,290 lines inline tests | 193 |
| `ngx-http/src/config.rs` | 5,160 | config types (~640); server/location matching + merge (~620); directive parsing (~990); `ConfigError` (~120); tests (~2,480) | 66 |
| `ngx-http/src/modules/builtin.rs` | 2,483 | 10 module structs + phase/filter/log handlers (core/ssl/access_log/gzip/sub_filter/try_files/proxy/fastcgi/static/concat) | — |
| `ngx-http/src/h2/conn.rs` | 2,183 | `H2Conn` wire state machine + frame dispatch | 29 |
| `ngx-http/src/static_mod.rs` | 1,824 | static serving: path mapping/alias/range/autoindex/etag/304 | 32 |
| `ngx-http/src/fastcgi.rs` | 1,415 | FastCGI protocol layer (record framing / request build / response scanner / head parser) | 21 |
| `ngx-main/src/master.rs` | 1,397 | master/worker process cycle + signals | 16 |
| `ngx-main/tests/master_e2e.rs` | 1,310 | master/worker e2e | 18 |

- Test baseline: workspace 803 passing (session 45 libtest count);
  710 `#[test]`/`#[tokio::test]` attributes across sources (the
  difference covers doc tests and harness counting).
- `http_server`'s external surface is narrow: only `HttpServer`,
  `ServerHandle`, `WORKER_SIGNAL_SET` are referenced outside the
  file (`ngx-main/src/master.rs`, `ngx-http/tests/modules_assembly.rs`)
  — internal reorganization risk is contained.
- Coverage baseline: line 91.99% / region 91.77% (session 28
  llvm-cov) — re-measured at phase E.

## 4. The privacy constraint that governs the split strategy

`HttpServer` carries ~35 **private** fields spanning domains: event
core (ring/slab/listeners), lifecycle (draining/noaccept/
max_connections), DNS (dns_tx/rx/cache/waiters), deadlines, access
log buffers, upstream scheduling (rr_state/peer_health), connection
pools (upstream_pool/fastcgi_pool), armed-read retention, TLS
(tls_listeners/default_server_idx/listener_groups).

Rust privacy: a private item is visible only in its defining module
**and its descendants**. Therefore any `impl HttpServer` method
touching those fields must live inside the `http_server` module
tree. Consequences for the plan:

- **Phase A is pure code motion inside the tree**: `http_server.rs`
  becomes an `http_server/` directory subtree; types, impl blocks,
  constants, and tests move into child modules (descendants keep
  full access to the parent's private items). **Zero visibility
  changes, zero signature changes, zero logic changes** — the
  compiler is the gate (any accidental coupling change fails the
  build), the suite is the behavior lock.
- Deep decoupling (field visibility widening, component structs,
  trait boundaries) is **phase D**, evidence-driven, with hot paths
  kept simple and zero-cost.

## 5. Target organization

### 5.1 Crate level (already nginx-mirrored — keep)

| crate | nginx source | role |
|---|---|---|
| `ngx-core` | `src/core/`, `src/os/` | memory/buffer, lists, log, atomics, utils |
| `ngx-event` | `src/event/`, `src/os/unix/` | event loop (io_uring), timers, signals, listeners |
| `ngx-conf` | `src/core/ngx_conf_file.c` et al. | config lexing/parsing, directive registry |
| `ngx-http` | `src/http/`, `src/http/modules/` | HTTP parsing, request handling, feature modules |
| `ngx-main` | `src/core/nginx.c`, `src/os/unix/ngx_process_cycle.c` | main, master/worker model, signals |

### 5.2 Phase A target: `ngx-http/src/http_server/` subtree

Every file carries an English doc comment with its nginx `cf.`
mapping. The tree is the target shape, not a straitjacket — exact
placement follows cohesion and is decided per slice:

```text
http_server/
  mod.rs        — module doc, shared imports/constants, Task,
                  AcceptCtx, SignalTask, HttpServer + Drop,
                  ServerHandle, WORKER_SIGNAL_SET, lifecycle
                  (bind/with_*/run/handle/limits), accept/heartbeat/
                  signal registration, dispatch (the CQE router),
                  idle sweeps, listener-group helpers
                  (cf. ngx_http.c + ngx_http_request.c skeleton)
  deadline.rs   — DeadlineKind/DeadlineEntry/DeadlineTable,
                  arm/fire/check (cf. ngx_add_timer/ngx_del_timer
                  semantics; heartbeat-driven)
  conn.rs       — ConnState, HttpConn (+Drop), on_read/feed_read_data,
                  on_write, write completion + sync-write fast path,
                  finish_response, commit_write, body_complete,
                  GzSink/GzStream write-path helpers
                  (cf. ngx_http_request.c handler flow +
                  ngx_http_write_filter_module.c)
  request.rs    — request validation, error pages, phase/log-phase
                  runners, keep-alive decisions, content-length and
                  URI helpers (cf. ngx_http_process_request_* +
                  ngx_http_special_response.c)
  tls.rs        — TlsSession, handshake completion, SNI resolution
                  and config building, TLS material loading, encrypt
                  path (cf. ngx_http_ssl_module.c)
  upstream.rs   — ProxySession/phases/stream state, peer
                  meta/health, upstream RR + least-conn + hash
                  scheduling, upstream pool, the whole proxy state
                  machine (connect/send/receive/relay/retry/finalize)
                  (cf. ngx_http_upstream.c/.h +
                  ngx_http_upstream_round_robin.c) — named
                  `upstream` rather than `proxy` to avoid colliding
                  with the `crate::proxy` module alias (E0255) and
                  to mirror ngx_http_upstream.c more closely; kept
                  as a single file at ~2.2k lines (single
                  responsibility, nginx's own ngx_http_upstream.c
                  is ~3.9k lines — judgment over a line threshold)
  fastcgi.rs    — FastcgiSession/phases/stream state, responder
                  pool, the fastcgi state machine (connect/send/
                  receive/stream/finalize) (cf.
                  ngx_http_fastcgi_module.c)
  h2/           — realized as a subdirectory (the domain passed the
                  ~2k-line threshold):
    mod.rs      — h2 task/stream types (H2Shared, H2Op, H2Up,
                  H2UpstreamStream, H2Queued, H2ReqOutcome,
                  H2Backend), dispatch_h2/feed_h2/serve_h2_request/
                  write_h2_frames wiring
    stream.rs   — stream spawn/ready/complete/park/window machinery
    upstream.rs — h2 read relays (proxy/fastcgi backends)
                  (cf. src/http/v2/ngx_http_v2_stream.c + the v2
                  request handlers)
  file_io.rs    — FileSess/SpliceSess, file-read and splice waves,
                  sync file fast path, streaming start
                  (cf. the sendfile-off static handler path +
                  ngx_http_copy_filter_module.c)
  dns.rs        — DnsJob/DnsResult/DnsCache/DnsWait/H2DnsWait,
                  drain_dns (cf. the ngx_resolver integration layer;
                  the wire protocol stays in crate::dns)
  util.rs       — socket/address helpers, fnv1a, small free
                  functions (peer_addr_of, set_nodelay,
                  make_upstream_socket, ci_contains, utf8_view ...)
  tests/        — realized as a 12-file tree (all 193 inline tests
                  placed via an explicit domain table + helper
                  cross-domain usage analysis; zero test-logic
                  changes, shared harness stays in mod.rs so the
                  tree keeps full access to the parent's private
                  items)
    mod.rs      — shared harness (server builders, HTTP client
                  helpers, tempdir/fixtures) + all domain modules
    h1.rs       — HTTP/1.x handling, keepalive, pipelining
    h2.rs       — HTTP/2 framing, multiplexing, h2c upstreams
    upstream.rs — proxy/upstream/round-robin/retry/pool
    fastcgi.rs  — fastcgi relay/pool/params/streaming
    tls.rs      — TLS handshake/SNI/material
    static_file.rs — static serving, range, autoindex, etag
    filters.rs  — header/body filter chains (gzip, sub_filter,
                  chunked, headers-last, ...)
    timeout.rs  — deadlines, keepalive/client-header timeouts, drains
    request.rs  — request-line/header parsing edge cases, method/
                  URI handling, error pages
    server.rs   — server-level behaviors (vhosts, listen options,
                  worker/lifecycle surface)
    misc.rs     — utils, logging, pools, misc unit-level tests
```

The wire-protocol modules keep their places: `parse/` (cf.
`ngx_http_parse.c`), `h2/{frame,hpack,conn}` (cf. `src/http/v2/`),
`proxy.rs`/`fastcgi.rs` top-level protocol layers, `chunked.rs`,
`uri.rs`, `response.rs`, `access_log.rs`, `gzip.rs`, `http_date.rs`,
`variables.rs`, `dns.rs`, `static_mod.rs`, `modules/`.

### 5.3 Phase B targets

```text
config/                     (cf. ngx_conf_file.c + core-module config side)
  mod.rs   — pub re-exports (paths crate::config::* stay stable)
  types.rs — config structs and overrides
  server.rs— ServerConfig/LocationConfig + name/location matching
  parse.rs — directive parsing (parse_http*, unknown_directive, ...)
  error.rs — ConfigError
  tests/   — the 66 inline tests split by domain

modules/                    (cf. src/http/modules/ — one file per module)
  mod.rs        — registry, phase engine, scopes, contexts, plans
  core.rs       — CoreModule (cf. ngx_http_core_module.c)
  ssl.rs        — SslModule (cf. ngx_http_ssl_module.c, directive side)
  access_log.rs — AccessLogModule (cf. ngx_http_log_module.c)
  gzip.rs       — GzipModule (cf. ngx_http_gzip_module.c)
  sub_filter.rs — SubFilterModule (cf. ngx_http_sub_filter_module.c)
  try_files.rs  — TryFilesModule
  proxy.rs      — ProxyModule (cf. ngx_http_proxy_module.c)
  fastcgi.rs    — FastcgiModule (directive/param side)
  static.rs     — StaticModule (cf. ngx_http_static_module.c)
  concat.rs     — ConcatModule
```

### 5.4 Phase C targets (evaluated per item, evidence-driven)

- `fastcgi.rs` → `fastcgi/` directory (protocol layer files) if the
  server-machinery split in phase A leaves it cohesive enough
- `static_mod.rs` (1,824) → split along range/autoindex/etag/alias
  boundaries, or moved under `modules/` — decided by usage analysis
- `h2/conn.rs` (2,183) — nginx's own `ngx_http_v2.c` is ~4.6k
  lines; split only if responsibility boundaries are crossed
- `ngx-main/src/master.rs` (1,397) — cf. `ngx_process_cycle.c`
  (~1.7k lines in nginx); split only on real boundary evidence
- DNS consolidation review: `crate::dns` (wire) vs
  `http_server/dns.rs` (cache/integration) vs `config` resolver
  types — one coherent resolver story

## 6. Phase plan

| Phase | Branch | Scope | Gate |
|---|---|---|---|
| A | `refactor/split-http-server` | decompose `http_server.rs` (22.4k) into the §5.2 subtree; split its 193 inline tests into `tests/` per domain | full suite green on VM; fmt/clippy clean; VM example suite; demo-server deploy + suite + smoke |
| B | `refactor/split-config-modules` | `config.rs` (5.2k) → `config/`; `modules/builtin.rs` (2.5k) → per-module files | same |
| C | `refactor/split-remaining-large` | §5.4 items, evidence-driven | same |
| D | `refactor/decouple-server-state` | coupling reduction inside `HttpServer`: componentize state (pools / deadlines / DNS as owned sub-structures with behavior), trait boundaries only where they isolate a real change reason; hot paths stay zero-cost | same + benchmark sanity (no regression vs the session-45 numbers) |
| E | `refactor/rust-idiomatic-coverage` | rust-code-review checklist pass (error handling, enum state machines, iterator opportunities, `unsafe` audit with per-site justification); test-coverage audit + llvm-cov re-measure; final dual-environment verification | same + coverage report |

Phases run in order; a phase merges before the next starts (main
stays green). Each phase is itself split into small verifiable
slices.

## 7. Per-slice workflow and verification matrix

Per slice:

1. **Research** — the nginx `cf.` mapping for the moved code (+ web
   search where protocol semantics matter); findings recorded.
2. **Move** — pure code motion; no signature/logic changes; comment
   language discipline (English comments, Chinese strings).
3. **VM gate** — `cargo check` → targeted tests → full workspace
   suite (`scripts/dev.sh test --workspace`); `cargo fmt`;
   `cargo clippy` warning-free.
4. Phase boundary adds: VM example suite (`example/deploy.sh` +
   `example/test.sh`); demo-server environment (deploy latest
   binary, example suite, smoke).
5. **Tidy + merge** — squash intermediate commits into a few
   accurate ones (subjects without `(#N)`), bilingual docs synced in
   the same commit, PROGRESS.md session entry, ISSUES.md entry for
   any problem found (fixed or not), PR → CI → squash merge.

Performance note: refactoring must not regress the measured
baselines (session 45: B 74–79% / D 89–92% of nginx, medians). Phase
D/E gates include a benchmark sanity run; any hot-path- touching
slice is cross-checked with the bench harness when feasible.

## 8. Progress log

- **Session 46 (2026-12-31)**: inventory (§3) + design + discipline
  recorded; baseline workspace suite re-run in the dev VM before
  changes. Phase A started: `http_server.rs` decomposition into the
  §5.2 subtree.
- **Session 46, Phase A landed**: 6 slices on `refactor/split-http-server`
  (scaffold → leaf domains → large domains → test migration →
  per-domain test split → h2 subdivision); final shape 25 files
  under `http_server/` (largest 2,325 = `tests/upstream.rs`), mod.rs
  1,071 lines. Deviations from the §5.2 target, all recorded above:
  `upstream.rs` naming (E0255 vs `crate::proxy` alias, kept single
  file at ~2.2k), `h2/` subdivided as planned, `tests/` realized with
  3 extra domain files (filters/request/server). Gates per slice:
  workspace suite 803/803 ×6, dual-mode (lib + unittests) zero
  warnings, clippy `--all-targets -D warnings`, fmt clean. Dual-
  environment verification passed: VM (suite + example 101/101 +
  demo-site restart smoke) and demo server (rebuild + suite 101/101 +
  demo-site restart + deploy smoke incl. public endpoints). Full
  narrative in `docs/PROGRESS.md` session-46 record; PR #45.
- **Session 46, Phase B started**: PR #44/#45 merged into main
  (5c00e86/dc6ea3a); branch `refactor/split-config-modules` created
  from main. Inventory: `config.rs` 5,160 — consts ~19 / HttpConfig
  struct ~79 / config structs+overrides+resolver ~560 / ServerConfig·
  LocationConfig·CompiledRegex + matching ~490 / impl HttpConfig ×2
  (effective_* resolution + find_* lookups) ~375 / ConfigError ~119 /
  parse entry + directive helpers ~980 / **66 inline tests ~2,483**.
  `modules/builtin.rs` 2,483 — 10 module structs+command tables+
  handlers (Core 420 / Fastcgi 323 / Proxy 198 / TryFiles 189 /
  SubFilter 158 / Concat 138 / Gzip 123 / AccessLog 119 / Static 56 /
  Ssl 55) / default_modules+default_registry assembly ~25 / **7
  inline tests ~645**. `modules/mod.rs` 843 (registry/phase engine/
  scopes/contexts/helpers + 5 tests + `pub use builtin::*`). Slice
  plan: **B1** scaffold (config.rs → config/mod.rs pure move) →
  **B2** config subtree (mod.rs re-exports / types.rs / http.rs —
  HttpConfig+resolution+lookups, a separate change reason from the
  structs so §5.3's tree gains http.rs by cohesion / server.rs /
  parse.rs / error.rs; re-exports mirror each item's exact
  visibility — `pub use` vs `pub(crate) use` — keeping
  `crate::config::*` paths and API surface stable) → **B3** config
  tests split by domain (66) → **B4** builtin per-module files
  (small six first, then core/proxy/fastcgi;
  default_modules/default_registry → mod.rs as the registry-assembly
  point, cf. ngx_http.c's `ngx_http_modules[]`; module structs
  re-exported so `crate::modules::*` paths stay stable). Watch
  items: `static` is a Rust keyword — modules/static.rs needs
  `mod r#static;` or a renamed file (verify at B4); private helper
  fns must stay co-located with their users or gain
  `pub(in crate::config)` for cross-submodule/test access (Phase A's
  E0624 lesson); config tests live in config::tests (descendants of
  config) so private items of parse/server submodules are NOT
  visible to them without widening.- **Session 46, Phase B landed**: 5 commits on
  `refactor/split-config-modules` (kickoff inventory → B1 scaffold →
  B2 config subtree → B3 config tests by domain → B4 builtin per-module
  files); PR #46. Final shape: `config/` = mod.rs 94 lines (module doc +
  visibility-mirrored re-exports + the 6 DEFAULT_* consts + the tests
  decl) + error 112 / http 469 / types 590 / server 579 / parse 965 +
  tests/ 6 files (shared harness mod 33 + parse 29 / server 8 / http 7 /
  upstream 14 / fastcgi 8 = 66 tests). `modules/` = 10 module files
  (core 433 / fastcgi 514 / sub_filter 372 / gzip 243 / proxy 206 /
  try_files 197 / access_log 192 / concat 139 / static 64 / ssl 61 —
  each with an English doc header + nginx cf. mapping) + testkit.rs
  (cfg(test) shared harness: the 5 builders, pub-injected) + mod.rs
  (registry / phase engine / scopes + the 10 mod decls + 10 struct
  re-exports + default_modules/default_registry assembly — the
  registry-assembly point, cf. the ngx_modules[] order contract) + the
  inline registry tests kept. Deviations from the §5.3 design tree:
  config gains http.rs (HttpConfig + effective-resolution/lookups = a
  separate change reason from the structs); the 7 builtin tests stay
  co-located in their 4 tested modules (they call the cluster-private
  handler fns directly — co-location keeps them private, zero widening;
  unit tests follow their source), the 5 shared builders went to
  testkit.rs rather than a tests/ tree; the `static` module =
  `mod r#static;` (keyword — rustc file lookup verified with a scratch
  experiment). Mechanisms & lessons: visibility-mirrored re-exports
  (pub use vs pub(crate) use per the original visibility — both
  crate::config::* and crate::modules::* paths and the API surface stay
  stable); rustfmt wraps long use groups (the surface scanner must
  handle multi-line groups); indented test-block imports are invisible
  to column-0 import parsers (dedent the tests-header region only —
  fn-body-local uses are not hoisted); `use super::*;` parses with base
  "super::*" (filter bases ending in "*" or the glob leaks into the
  rendered imports); duplicate pool entries render twice → E0252
  (dedupe by (base, members)); test-only imports go test-local (the
  lib/test dual-mode warning split); comment false positives in
  need-analysis get pruned per file; the QUIT-restart ops lesson
  (details in local memory, not the repo): signal the MASTER pid —
  quitting a worker leaves the master alive, which respawns an
  old-binary worker holding the port (the new bind then fails with
  EADDRINUSE); drain waits must poll while master or workers are alive
  and confirm the port is released before restarting. Gates per slice:
  workspace suite 803/803 ×4, dual-mode zero warnings, clippy
  --all-targets -D warnings, fmt clean. Dual-environment verification
  passed: VM (suite + example suite 101/101 + demo-site instances
  restarted, deploy smoke passed, fresh inodes) and demo server
  (rebuild + deploy exit 0 + suite 101/101 + demo-site restart +
  deploy smoke passed incl. public endpoints, fresh inodes).

# Development progress log

> 🌐 **English** (default) | [中文](PROGRESS.zh.md)

> **This file must be updated at the end of every development
> session.** When continuing work, read the "current status" and
> "next steps" sections first.

## Current status

- **Milestones**: **M0–M8 all ✅**; **M9 ✅** (quality & performance:
  CI completion / benchmarks / user manual + extras close_notify,
  location exact/^~/regex matching, HTTP/1.1 pipelining).
  Architectural leftovers (streaming trio, h2 proxy_pass, etc.) moved
  to the long-term backlog — rationale in the benchmark report
  (no functional gap under the buffered architecture; throughput
  superseded by session 22 — see the report's session-22 section
  and the "Last updated" bullet below)
- **Last updated**: 2026-12-31 (session 46: **refactoring program —
  Phase A + B landed: http_server.rs (22,438 lines) → nginx-mirrored
  module tree (25 files, largest 2,325; merged PR #44/#45); config.rs
  (5,160) → config/ subtree (mod 94 + error/http/types/server/parse +
  tests/ 66 by domain) and modules/builtin.rs (2,483) → 10 per-module
  files + testkit.rs + mod.rs registry assembly (PR #46) — pure code
  movement, zero logic change; workspace suite 803/803 at every slice;
  dual-environment verification passed; design + discipline saved in
  docs/refactoring.md — details in the session-46 record
  below**. Session 45: **external-dependency
  closure — CI remote-ization verified (Actions enabled; ci.yml runs
  on every PR and main push); demo suite redeployed on the latest
  main binary in both environments (example suites 101/101 + deploy
  smoke); wrk benchmark unblocked via the distro official package —
  harness `GEN=wrk` (keep-alive-native B/D cross-validation) + `ONLY=`
  filter landed; same-day 3-round medians: B 74-79% / D 89-92% of
  nginx, the two generators agreeing within ~4.5pp; the same session
  landed the sub_filter fix (the three streaming-relay eligibility
  gates — fastcgi h1/h2, proxy — check sub_filter applicability,
  gzip-gate precedent, so an active replacement routes those
  responses through the buffered path instead of being silently
  skipped; `sub_filter_filter` header clearing reaches nginx parity;
  +5 tests, workspace 798 → 803) — details in the session-45 record
  below**. Session 44: **FastCGI h2 client
  support — the last FastCGI v1 residual: the h2 stream task carries
  the fastcgi backend (a backend enum over the shared h2 wire
  plumbing), the streaming relay parity + the buffered fallback with
  the h2 wire rules, keep_conn pooling at the h2 completion, the
  upstream-write EAGAIN retry; test-driven + dual-environment real
  php-fpm e2e; workspace 786 → 798, clippy/fmt clean — details in
  the session-44 record below**. Session 43: **FastCGI streaming
  relay (residual C1) — the incremental response relay mirroring the
  proxy relay: the incremental head parse (the optional status line /
  the php-fpm `Status:`-header shape), END_REQUEST-keyed termination,
  the gzip-gated buffered fallback, keep_conn pooling at stream
  finalize; test-driven + dual-environment real php-fpm e2e;
  workspace 770 → 786, clippy/fmt clean — details in the session-43
  record below**. Session 42: **FastCGI keepalive —
  `fastcgi_keep_conn` + the responder connection pool (single-target
  reuse, an enhancement over nginx's upstream-group-only caching),
  test-driven + dual-environment real php-fpm e2e; workspace 765 →
  770, clippy/fmt clean — details in the session-42 record below**.
  Session 41: **seven-PR arc — the reload listen-set EADDRINUSE fix + the fork-test hang root-cause
  (PR #29/#30), virtual-host SNI/Host listener scoping + port
  stripping (#31), and the FastCGI module completions: `fastcgi_index`
  (#32), the `fastcgi_*_timeout` per-phase directives (#33), variable
  `fastcgi_param` values (#34) and unix-socket `fastcgi_pass` targets
  (#35); workspace 746 → 765, clippy/fmt clean; dual-environment
  (dev VM + demo server) real php-fpm e2e per item where applicable —
  details in the session-41 record below**.
  Session 40: **FastCGI
  module (形态B) landed — the full protocol layer (record framing /
  request assembly / incremental response scanner / status inference
  incl. the php-fpm `Status:`-header shape), `fastcgi_pass` /
  `fastcgi_param` / `fastcgi_split_path_info` directives with
  inheritance, and the `FastcgiSession` pipeline state machine
  (gzip filter chain applies; h2 → 501); workspace 722 → 746,
  clippy/fmt clean; real php-fpm 8.3 e2e verified in the dev VM
  (params exact, 404 passthrough, split path info); demo site
  deployed in the VM through anginx (wizard automated, homepage
  / posts / feeds / admin console all verified); PR #25 merged and
  the server redeployed on the new main (suite 101/101 + QUIT drain
  PASS + liveness all 200) with the demo site deployed on the server as
  well (public exposure pending the security-group rule for 18098) —
  details in the session-40 record below**.
  Session 39: **example
  data-volume test expansion — backend `/api/data` deterministic
  bulk endpoint + test.sh group J (13 assertions: 1MiB proxied
  response sha256 over h1/h2c/TLS-h2, 256KiB chunked streaming,
  gzip on a large proxied JSON, 1MiB request bodies CL/chunked/h2c,
  client_max_body_size boundary, concurrent 4×1MiB downloads, h2
  multiplexing) → suite 88 → 101 all pass; the new tests surfaced
  three real defects, all fixed: the h2 stream-level receive window
  was never replenished (uploads > 64KiB per stream stalled), the
  chunked request-body limit was measured against the raw encoded
  buffer (nginx applies it to the decoded total), gzip was never
  applied to proxied responses (filter chain bypassed — streaming
  gate + finish_proxy chain + CL/TE clearing); workspace 719 → 722
  tests, all pass; details in the session-39 record below**.
  Session 38: **CI h2 window-test
  flake root-caused and fixed — curl ≥ 8.16 replenishes its stream
  window at setup (two WINDOW_UPDATEs in the opening batch, +10420225
  each); anginx's lazily-created (dispatch-time) stream-window entry
  dropped them as unknown-stream, leaving the gated relay parked at
  truth 0 after exactly one window (65536 bytes = the CI signature)
  with the client never replenishing again; fix: the entry is created
  at stream open (`on_headers`) — deltas land on arrival, genuinely
  unknown streams still dropped (RFC §6.9); kept as hardening: the
  EAGAIN→POLLOUT write-path parity (ngx_retry_write) + the park-decision
  credit re-check; regression unit test with verified negative control
  + 3 socket-pressure tests; CI load repro 7–9/10 → 0/5; workspace
  715 → 719 tests, all pass; details in the session-38 record
  below**. Session 37: **ledger tail —
  (1) the gzip flake observation closed as not reproducible (10
  consecutive full-suite parallel rounds, test reviewed deterministic);
  (2) the B/D residual advanced with the static-file open-first
  restructure — `serve_path` opens first and fstats the handle (one
  path walk, the ngx_http_static_handler shape), the handle rides the
  response (`StreamedFile.fh`) through every consumer; strace-verified
  mechanism, server-bound measurement ut flat / st −7.1% / total
  −5.1% (12/12 pairs), the gap to nginx narrowed +29.5% → +24%;
  workspace 713 → 715 tests, all pass; details in the session-37
  record below**. Session 36: **allocation-free
  `HttpResponse::serialize` rewrite retry landed under the
  server-bound protocol — direct byte writes replace the per-line
  `format!`/`to_string` path; measured B-class ut −25.4% / st flat
  (−3.4%) / total −13.1%, 12/12 pairs consistent, RPS 235k → 262k;
  the session-25 net regression confirmed as the pacing-churn
  artifact; workspace 710 → 713 tests, all pass; the ISSUES
  serialize entry closed — the batch's last item; details in the
  session-36 record below**. Session 35: **h2 relay
  window gating — the emission funnel consumes the shared mirror's
  credit (min(conn, stream) window), an exhausted window parks the
  stream (`H2Op::WindowWait` + `relay_hold`) and the conn task wakes
  it with a NOP SQE on WINDOW_UPDATE; single-source accounting: the
  truth in H2Conn (relay streams get their entry at dispatch), the
  mirror decrements in the stream task, the spend absorbed + mirror
  overwritten at every feed; END_STREAM rides the last chunk only;
  raw-frame boundary test with a verified negative control;
  workspace 707 → 710 tests, all pass; details in the session-35
  record below**. Session 34: **master respawns workers regardless of the death cause (mirrors NGX_PROCESS_RESPAWN — signal deaths / non-zero exits) + the crash-loop guard (1 s window / 5 consecutive rapid deaths → stop respawning + error log; a healthy interval resets the count); the service survives a single crash — the respawn e2e covers SIGKILL; workspace 704 → 707 tests, all pass; details in the session-34 record below**. Session 33: **proxy_intercept_errors
  directive — the opt-in upstream-error interception wired into all
  three upstream-complete paths (buffered `finish_proxy`, streaming
  start before relay, h2 stream tasks via the new `h2_fail_wa`); hit =
  directive on + status ≥ 300 + error_page-list match (the session-29
  inheritance chain); a 401 intercept carries the upstream
  WWW-Authenticate values; default-off pass-through unchanged;
  workspace 698 → 704 tests, all pass; details in the session-33
  record below**. Session 32: **client_header_timeout
  directive + request-wait deadline — the `DeadlineKind::ClientHeader`
  fixed absolute window (armed at accept / handshake completion / a
  subsequent cycle's first partial read / the h2 pre-first-request
  wait; cleared at header completion and the first h2 stream); fire:
  h2 → GOAWAY(PROTOCOL_ERROR), partial request → 408, no request bytes
  → silent close — the fire path shuts the read side down first
  (SHUT_RD) so the armed-read io_uring file reference cannot swallow
  the FIN; workspace 689 → 698 tests, all pass; one new open ledger
  entry (a one-off gzip-test flake under parallel load); details in
  the session-32 record below**. Session 31: **flaky
  fd-close verification tests hardened — the two 2026-12-29
  `proxy_session` tests probe the closure through the socketpair
  peer (`MSG_DONTWAIT` recv → EOF) instead of asserting the bare fd
  number — race-proof under the parallel suite; production code
  untouched; 10 consecutive rounds of the proxy_session group green
  under full parallel load, workspace 689/689; the ISSUES ledger
  batch closure starts here (user directive: 全部完成); details in
  the session-31 record below**. Session 30: **graceful drain for idle
  h2 connections + heartbeat idle reaping — `H2Shared.idle_since`
  stamped at the last-stream completion (cf. the
  ngx_http_v2_handle_connection keepalive arm), a ≈1 s sweep reaps conns
  idle beyond keepalive_timeout (immediately while draining, cf.
  ngx_exiting), and `close_idle_connections` now includes the idle h2
  conns (QUIT drain no longer hangs on the browser's idle keepalives);
  the queued-continuation single-active-stream discipline gap fixed
  (busy/active restore); the conn-read buffer retention hardened
  (Box→Arc + armed_reads — the session-28 pattern's conn side);
  workspace 687 → 689 tests, all pass; the demo-server QUIT-drain
  verification rides the next redeploy**. Session 29: **error_page intercepts
  upstream-generated 5xx — the synthesized-failure paths (proxy
  timeouts, h2 streams, chunked body errors, h2 request errors)
  resolve the error_page list through the location inheritance chain
  (http-level-only before — server/location configs were silently
  skipped); the buffered proxy-complete path passes real upstream
  responses through as-is (`proxy_intercept_errors` off default —
  consistent with the streaming path); the `=code` overwrite + custom
  page delivery verified on h1 + h2c**; workspace 683 → 687 tests,
  all pass; 4 new unit tests; demo-suite expectations updated (checks
  86 → 88, server redeploy + run pending); one new open ISSUES entry
  (`proxy_intercept_errors` directive not implemented); details in
  the session-29 record below). Session 28: **demo-site
  browser-level fixes — the h2 frame layer (HEADERS inline-PRIORITY
  strip + priority fold, PRIORITY frame length RFC-conformant
  5-octet), the h2 send-window headroom push (the reused-connection
  transfer deadlock), the failed-stream upstream fd never pooled
  (pool poisoning → silent 502), the TLS large-body truncation (the
  rustls 64 KiB send-buffer limit → feed-and-drain loop), the
  armed-read buffer UAF (the armed_reads registry → the worker
  SIGSEGV), the EINTR retry, the chunked release-mode panic and the
  TLS demo-conf feature mirroring + suite expansion; two open
  observations logged (error_page does not intercept upstream 5xx —
  vendor-verified deviation; the master does not respawn
  signal-killed workers — deliberate deviation); branch
  `fix/h2-gzip-materialize`; workspace 672 → 679 tests, all pass;
  the demo suite 86/86 ×3 rounds + the Edge browser test fully
  green; details in the session-28 record below**. Session 27,
  part 2: **demo-site
  HTTPS fixes — the h2 + gzip materialization fix (the blank-page
  layer: `materialize` compresses the body under the announced
  `Content-Encoding: gzip`) + the TLS ALPN dual-protocol fix
  (h2 + http/1.1 — an http/1.1-only client was rejected at the
  handshake) + the demo suite expanded 70 → 81 (browser-scenario
  HTTPS regressions); one open ISSUES entry logged (graceful drain
  excludes idle h2 conns — QUIT hangs on browser keepalives);
  branch `fix/h2-gzip-materialize`; workspace 669 → 672 tests, all
  pass; details in the session-27 record part 2 below**. Session 27
  part 1 (branch `fix/h2-browser-compat`, PR #10 — merged): the h2
  frame-layer fixes (cross-read frame reassembly + protocol-error
  GOAWAY; the inline PRIORITY-field strip was deduped at the merge
  in favor of the session-28 conn.rs fold — workspace 683/683 after
  the merge). Session 26 (2026-12-29):
  **B/D special — remaining
  targets landed (parser/lookup constants + proxy per-request
  machinery, one zero-allocation hot-path bundle); the server-bound
  (parallel-ab) measurement protocol removes the pacing-churn
  artifact — B ut −13.4% / total −5.8%, D ut −13.3% / total −2.6%,
  consistent across all pairs; branch commits squashed + pushed** —
  branch `perf/bd-hotpath-microopt`; workspace 665/665; details in
  the session-26 record below). Session 25: **B/D micro-optimization
  special opened — syscall consolidation landed (`serve_path` single
  probe + `read_range` pread: 6 → 3 file syscalls per request,
  B-class CPU/req −16.5%) + construction-side allocation cleanup
  landed (measured neutral, kept on mechanism); the allocation-free
  serialize rewrite was investigated and reverted (net regression —
  perf follow-up identified the mechanism candidate: pacing churn
  under the ab-paced load)** — branch `perf/bd-hotpath-microopt`;
  workspace 664/664; details in the session-25 record below). Session 24:
  **issue-ledger items — heartbeat-driven deadline tracking replaces
  the per-request timeout SQEs** (branch `perf/timeout-sqe-heartbeat`):
  the timeout-SQE accumulation entry and the stale `listener.rs`
  comment entry landed; a new open entry logged (flaky `close_fd` unit
  tests — fd-reuse race, pre-existing); workspace 664 → 668 tests, all
  pass; demo suite 70/70; details in the session-24 record below). Session 23:
  **io_uring burst-semantics verification + burst-handling plan
  drafted** — docs-only session; plan in `docs/burst-handling.md`
  (+ zh), implementation queued per user decision; details in the
  session-23 record below). Session 22:
  **performance special —
  reproducibility infrastructure + handler-context IO optimizations**
  (branch `perf/bench-repro-static-fastpath`): bench-m9.sh upgraded
  (CPU pinning, substantial warmup, ≥3s run lengths, sanity filter,
  CV% metric, env snapshot); four wave-model optimizations mirroring
  nginx handler-context IO — synchronous file fast path (≤64KiB
  inline read), synchronous write fast path (≤64KiB non-TLS direct
  `write(2)` with inline completion, pipeline-depth bound 16), 256KiB
  FileSess chunk buffer, synchronous upstream request write (D:
  4→3 waves). Results (ROUNDS=5 medians, pinned): A 102.2 / B 89.9 /
  C 101.3 / D 94.0 / F 99.1 / G 98.2% (session-start baseline:
  A 91.1 / B 65.4 / C 88.2 / D 96.8 / F 80.9 / G 97.0) — four of six
  scenarios at/above the ≥99% line; B/D below, root-caused to
  per-request CPU (+68%: 12.6 vs 7.5µs measured) with identified
  targets, dedicated follow-up queued. Two new open issues logged
  (timeout-SQE accumulation; B/D hot-path gap). Workspace
  661 → 663 tests, all pass; clippy zero warnings; visual load-test
  component added under `example/bench` (dashboard + control plane,
  bilingual READMEs. Session 21: **http_429 class gap
  fixed — FT_HTTP_429 (0x400, the nginx value) + parse token +
  status arm; the `updating` token deliberately not accepted
  (cache-only — inert without proxy_cache, noted at the constants);
  directive-group test extended + 429-retry integration test.
  ISSUES open section now empty**. Workspace 660 → 661 tests, all
  pass. Session 20: **upstream health
  accounting fixed per user go-ahead — class-dependent status-retry
  marking (5xx counts toward max_fails; 403/404 don't), connection
  failures count even when no retry follows, delivery reset made
  conditional (re-probe only); discovered + fixed the Complete-path
  status-retry dead-check (parse takes the status line into the
  product); new open issue logged: http_429 class gap (directive
  surface — queued for decision)**. Workspace 656 → 660 tests, all
  pass. Session 19: **all four organized
  issues fixed on `fix/issues-roadmap-followup` — streaming-path
  status-class retry (the decision now runs at streaming start,
  before the body reaches the client; >8KB streamed-502 regression
  test); cached-retry bump gated to single-server groups
  (multi-server budget stays N — the tried-mask equivalent);
  proxy_pass variable-args passthrough kept as an intentional
  deviation per user decision (documented in code + user-guide
  §8); user-guide §8 priority_limit row corrected (EN + ZH) + a
  proxy_pass URI deviation row added; streaming partial-write
  session drop fixed (worker-panic flake root cause — regression
  test added). New open issue logged: 5xx health counting (nginx
  counts 5xx toward max_fails; anginx resets fails)**; workspace
  653 → 656 tests, all pass. Session
  18: **ROADMAP/ISSUES
  organization pass — organized the current open issues + follow-up
  tasks across both docs; logged a new open doc-accuracy bug
  (user-guide §8 claims priority_limit unimplemented — it is,
  verified against code + test) and clarified the ROADMAP h2 PRIORITY
  pool-vs-backlog contradiction against vendor (priority_limit +
  serialized-waiting-queue weight ordering landed; nginx orders
  output-frame AND waiting queues by rel_weight); CI remote unblocked
  (SSH remote + ci.yml + PRs #1–#4). Code fixes await user
  confirmation**. Session 17: **example demo
  inspection — three fixes with regression coverage: deploy.sh
  wrote certs/large file outside example/ (relative paths vs the
  repo-root CWD); proxy_pass variable-URI templates leaked the
  location tail into the last query parameter (nginx uses the
  evaluated URI verbatim); the upstream retry cached-connection
  bump applied to every class (nginx gates it on FT_ERROR —
  single-server groups no longer retry read timeouts**; demo suite
  64 → 65 assertions, workspace 651 → 653 tests, all pass. Also
  codified the **issue-record + commit-hygiene discipline** (new
  bilingual issue ledger `docs/ISSUES.md`; this branch's commits
  reviewed and squashed to one per the new rule).
  Session 16: **branch discipline codified; example first-deploy
  test failures root-caused to a worker SIGSEGV — io_uring
  armed-read delayed-copy heap corruption — fixed with
  shutdown-before-close; daemon-mode bind failures made visible
  (bind moved before daemonize, mirroring ngx_init_cycle →
  ngx_daemon)**; each with a regression test.
  Session 15: example site updated to the current feature set; rust
  code review on the h2 failover diff — P2 fd double-close + three
  P3s fixed with regression tests; ALL code comments translated to
  English (~2450 lines repo-wide); comment-language rule broadened
  to every code comment. Session 14: candidate task pool fully
  completed — P0
  #1–#6, P1 #7–#11, P2 #12–#16, P3 #17–#18 all landed, one commit
  per item. Session 13: bilingual documentation, English default.
  Session 12: program unified under the name `anginx`. Session 11:
  rustdoc fully in English. Session 10: test hardening +
  benchmarking + environment deconstruction — coverage
  91.64%→92.34%; scripts/tests/benchmarks now run directly on
  Linux, local helpers untracked)
- **Crate naming**: internal crates use uniform `ngx-*` functional
  domain names — the former `crates/ioring-nginx` was renamed
  `crates/ngx-main`; the built binary name is the unified program
  name **`anginx`** (user-decided 2026-12-28; version banner / Server
  header / docs consistent; repo directory name unchanged. History:
  `ioring-nginx` → `iouring-nginx` (12-27) → `anginx` (12-28))
- **Test baseline**: all **664 tests pass** on Linux (workspace
  unit + integration + doctests, session-25 count — main base; change
  #1 is behavior-preserving and adds no tests); host-side
  pure-logic subset cross-platform; clippy --all-targets zero
  warnings; cargo fmt passes; **region coverage 91.71% / line
  92.31% (session-14 re-measure; master.rs reinforced to 83.61%
  region via fork/reap fault injection — session 10 baseline line
  92.34%)**

## Next steps

> **Session 46 (refactoring program)**: Phase A landed and merged —
> http_server.rs (22,438 lines) decomposed into the nginx-mirrored
> module tree (25 files; the 193 inline tests split into
> http_server/tests/ by domain); design + discipline in
> docs/refactoring.md. PR #44 (design) / #45 (implementation) merged
> into main (5c00e86 / dc6ea3a), merged branches cleaned up. Phase B
> landed and merged — config.rs (5,160) → config/ subtree (mod.rs 94 +
> error/http/types/server/parse + tests/ 66 by domain) and
> modules/builtin.rs (2,483) → 10 per-module files + testkit.rs +
> mod.rs registry assembly (PR #46); pure code movement, zero logic
> change, per-slice gates 803/803 + dual-environment verification
> passed (details in the session-46 record below). Then per the
> program (docs/refactoring.md §6): C (remaining large files,
> evidence-driven), D (server-state decoupling), E (rust-idiomatic
> pass + coverage re-measure). The feature/perf priority queue below
> remains valid.
>
> **The candidate development task pool is fully completed
> (session 14): P0 #1–#6, P1 #7–#11, P2 #12–#16, P3 #17–#18 all
> landed** — see the ROADMAP.md pool table and the session-14 record
> below. **Priority queue**: (1) B/D micro-optimization special —
> **essentially complete** (sessions 25–26, branch
> `perf/bd-hotpath-microopt`): target 1 (syscall consolidation on the
> sync file path) landed (6 → 3 file syscalls per request, B-class
> CPU/req −16.5%); the construction-side allocation cleanup landed
> (measured neutral, kept on mechanism); targets 3+4 (parser/lookup
> constants, proxy per-request machinery) landed in session 26 as a
> zero-allocation hot-path bundle — measured under the new
> server-bound protocol: B ut −13.4% / total −5.8%, D ut −13.3% /
> total −2.6% (all pairs consistent); the allocation-free serialize
> retry **landed in session 36** (branch `perf/serialize-rewrite-retry`
> — direct byte writes replace the per-line `format!` path;
> server-bound measurement B ut −25.4% / st flat / total −13.1%,
> 12/12 pairs consistent; the session-25 revert confirmed as the
> pacing-churn artifact); session 37 advanced the residual with the
> static-file open-first restructure (branch `perf/bd-open-first-file-path`
> — one path walk + fstat per request, st −7.1% / total −5.1%,
> 12/12 pairs) — the remaining gap is characterized (~1.0µs ut-side
> user-space constants + ~0.7µs st-side ring structure;
> perf-profile-driven work, deferred);
> (2) **burst-handling plan**
> (drafted session 23 — [`burst-handling.md`](burst-handling.md);
> implementation queued per user decision): **P1 timeout-SQE redesign
> LANDED session 24** (branch `perf/timeout-sqe-heartbeat` —
> heartbeat-driven `DeadlineTable` replacing the per-request
> `Timeout` SQEs); P0 unified ring
> push-failure policy (panic/stall → clean exit + master respawn),
> P2 reuseport per-worker accept spreading (optional — revisits the
> documented shared-fd deviation) and P3 defensive items stay
> queued per the 2026-12-29 deferral decision.
> Remaining external-dependency items: **all closed (session
> 45)** — CI remote verified (Actions enabled; ci.yml runs on
> every PR and every main push, run history confirmed incl. the
> session-44 merge); demo suite redeployed on the latest main binary
> in both environments (VM + demo server; example suites 101/101 +
> deploy smoke); wrk unblocked via the distro official package — harness
> `GEN=wrk` (keep-alive-native B/D cross-validation) + `ONLY=`
> scenario filter landed, same-day ab cross-check recorded in the
> benchmark report's session-45 section; open code/doc issues are
> tracked in ISSUES.md (open as of session 45: the B/D hot-path
> residual (~1.0µs ut-side user-space constants
> + ~0.7µs st-side ring structure, perf-profile-driven); session 44
> closed the FastCGI h2-client residual (branch `feat/h2-fastcgi`;
> design + implementation record in [`h2-fastcgi.md`](h2-fastcgi.md))
> — the FastCGI v1 scope residuals are fully closed; session 43
> closed the streaming-relay residual (C1 — branch
> `feat/fastcgi-streaming`; design + implementation record in
> [`fastcgi-streaming.md`](fastcgi-streaming.md)); session 42
> closed the FastCGI upstream-keepalive-pool residual (`fastcgi_keep_conn`
> + the responder connection pool); session 41
> closed four FastCGI ledger residuals — `fastcgi_index`, per-phase
> timeouts, variable params, unix-socket targets; the gzip flake
> observation closed as not reproducible — 10 full-suite rounds).
> HTTP/3 awaits re-evaluation; dynamic modules/kqueue declined;
> PQ excluded.

Below are historical "next steps" records (all completed/closed):

1. ~~Streaming architecture trio~~ **completed (sessions 6/7)**:
   io_uring async file reads, streaming proxy relay (CL/chunked/
   UntilClose), chunked response send (benchmark: large files 84% of
   nginx — sendfile absence remains)
2. ~~proxy_pass under h2~~ **h2c scoped implementation (session 7)**:
   dedicated stream task + single active stream + queued serialization;
   deviations in user-guide §8 (TLS-h2 → 501, no pool reuse,
   synchronous resolve). ~~No stream-level window enforcement~~
   **completed (session 8)**: connection/stream dual-layer windows +
   INITIAL_WINDOW_SIZE taking effect; ~~PRIORITY accepted but not
   scheduled~~ **scoped completed (session 8)**: queue dependency/
   weight ordering
3. ~~Small-item cleanup~~ **completed (session 6 backlog batch)**:
   SNI multi-certificates, daemon mode, WINCH noaccept, QUIT
   in-flight drain, chunked pipelining surplus bytes, upstream
   weighted round-robin, async DNS, h2 send-side flow control,
   worker_connections enforcement; USR2 binary upgrade (session 7 —
   execv + listen fd inheritance + .oldbin yield). Remaining: h2
   PRIORITY scheduling (scoped completed in session 8)
4. CI remote-ization (GitHub Actions activation — awaiting git
   remote configuration, excluded by the user); switching benchmarks
   to wrk/wrk2 (external repo builds restricted by the security
   policy, ab retained)
5. Remaining long-term backlog items **assessed and closed (session
   9)**: h2 PRIORITY tree / alias variables / DNS TTL / sub_filter /
   concat completed; structured module configuration keeps the status
   quo (modules.md §4.1); dynamic module loading / kqueue / HTTP/3
   deferral analysis in ROADMAP "Deferred-item analysis"

## M5 completion record (2026-12-27, session 4)

- **M5.1 proxy_pass buffered relay** (88955d6): proxy.rs pure-logic
  layer (build_proxy_request mirrors proxy_create_request: $proxy_host
  port rules, excluded-header set, empty-value header skipping;
  response header filtering mirrors hide_headers + hop-by-hop; body
  framing decision); http_server proxy state machine
  (ProxyConnecting/Sending/Receiving + io_uring Connect/Read/Write;
  incremental upstream response parsing: status line + header block
  line scan + chunked decode/CL/UntilClose; 502 failure path +
  error_page post-processing); e2e ×8
- **M5.2 upstream block + round-robin** (ed61632): upstream directive
  group (server addr[:port] [weight=N], IPv6); modulo round-robin;
  $proxy_host = group name (verified against vendor line 1141
  set_vars(&url)); keepalive residue-cleanup fix
- **M5.3 chunked request body receive** (531db15): TE: chunked
  admitted; fully buffered accumulation + decode_chunked completion;
  proxy relays decoded CL (mirrors proxy_request_buffering on);
  413/400 paths
- **M5.4 proxy timeout directive group** (ba95f15):
  proxy_connect/read/send_timeout (per-directive inheritance, default
  60s); Timeout SQE re-armed per operation (generation invalidation
  avoids cancellation); -ETIME → 504
- **M5.5 upstream keepalive** (87c2077): keepalive N directive; idle
  connection pool (pooling conditions: complete frame + upstream not
  closed + queue not full); reuse path skips connect;
  Connection: keep-alive request header
- **Deviation record (deferred to the M9 performance phase)**: the
  streaming trio — io_uring async file reads (static synchronous
  reads retained), streaming proxy relay (buffered relay retained),
  chunked send (buffered responses always CL, no functional gap); no
  retry on stale idle connection reuse; blocking DNS resolve (first
  address); weighted round-robin (weight parsed but not scheduled);
  pipelining; full location matching (radix tree/regex)

## M6 completion record (2026-12-27, session 4 cont.)

- **TLS (29baef3)**: rustls 0.23 (ring backend) + io_uring
  integration — `listen ... ssl` argument + ssl_certificate/
  ssl_certificate_key directives (PEM, loaded at bind time);
  TlsSession + ConnState::TlsHandshake dedicated handshake state
  machine (read/write SQEs share user_data, disambiguated by
  expecting_write); handshake completion switches to the plaintext
  pipeline (decrypted reads / encrypted writes reuse write_buf;
  mirrors ngx_ssl_read decrypting then feeding the same handler)
- **Semantics solidified during debugging** (recorded in code
  comments): pump exits on empty in_buf (wants_read idle deadlock);
  rustls may already cache the first request's plaintext at handshake
  completion (Finished arriving in the same packet) — drain
  immediately; read_plain tolerates WouldBlock; application data
  enters the writer() queue before write_tls encrypts and emits
- Tests ×2: TLS GET 200 (rcgen self-signed + AcceptAny), two
  keepalive requests on the same connection
- **Deviation record**: single certificate without SNI multi-cert
  selection; no close_notify; proxy_pass https upstream deferred;
  ring backend (PQ suites need aws-lc/cmake)

## M7 completion record (2026-12-27, session 4 cont.)

- **M7.1 frame layer + connection state machine (230edaf, pure logic,
  host-testable ×18)**: frame.rs 9-byte frame header parse/build +
  padding stripping + SETTINGS/WINDOW_UPDATE payloads; conn.rs H2Conn
  — preface check, SETTINGS ACK, PING echo, HEADERS/CONTINUATION
  block accumulation, stream completion detection, pseudo-header
  decomposition, response frame construction
- **M7.2 http_server integration (ad883ee)**: h2c prior-knowledge
  detection (first-block preface prefix accumulation) + TLS ALPN h2
  (post-handshake alpn_protocol check; preface spanning record
  fragments — feed_h2_tls accumulate-and-strip); serve_h2_request
  reuses the HTTP/1 validation/static pipeline; write_h2_frames
  encrypts output under TLS; server SETTINGS as the first frame
  (RFC 7540 §6.5)
- **Self-contained HPACK (h2/hpack.rs)**: the hpack 0.3 crate encoder
  is not interoperable with nghttp2 (static table entry 15 error +
  name-index collisions) — self-built decoder/encoder; static table
  verified item-by-item against vendor ngx_http_v2_table.c (61
  entries); **key fix**: integer escape continuation-byte weight
  starts at 2^0 (mirrors ngx_http_v2_parse_int shift=0) — previously
  wrongly starting at 2^7, causing curl POST header-block index
  explosion (InvalidIndex) and POST timeouts; Huffman decoding still
  reuses the crate's HuffmanDecoder (public API, verified with real
  input)
- Tests: e2e ×4 (h2c GET/multiplexing/POST + TLS ALPN h2, curl 8.5 +
  nghttp2 driven); hpack regressions ×5 (real curl POST block /
  escaped indices / dynamic table / roundtrip); pure logic 23 total
- **Deviation record**: proxy_pass under h2 → 501 (upstream state
  machine is connection-organized, conflicting with multiplexing —
  deferred); access log logged immediately (vs. HTTP/1 after write
  completion); send-side flow control not constrained;
  PRIORITY/ENABLE_PUSH ignored; encoder without Huffman/dynamic
  table (interop-correct, slightly lower compression)

## M8 completion record (2026-12-27, session 4 cont.)

- **master/worker process model (ef00128)**: mirrors
  ngx_master_process_cycle / ngx_worker_process_cycle /
  ngx_start_worker_processes / ngx_signal_process /
  ngx_create_pidfile —
  - master: listen binding (fds inherited across fork) → pid file
    ("%P%N" semantics) → fork worker_processes workers → blocking
    signalfd main loop (mirrors sigsuspend; the master has no event
    loop)
  - worker: reset the signal mask (inherits the master's blocked set →
    worker set — mirrors ngx_worker_process_init) → build HttpServer
    from inherited fds (own io_uring, created after fork) → event
    loop → exit
  - signal branches: CHLD reaping (clean exit of the current
    generation respawns — mirrors RESPAWN; non-zero exits don't
    respawn to prevent crash loops), TERM/INT termination (workers
    exit immediately), QUIT graceful (master closes listening fds —
    mirrors ngx_close_listening_sockets), HUP reload (re-read failure
    keeps the old generation; success forks the new generation +
    ngx_msleep(100) + old generation QUIT; unchanged listen addresses
    reuse fds / changed ones rebind; pid path change creates new /
    removes old), USR1 reopen (worker access logs close+open by path
    + error log reopened via ngx_core::log::reopen preserving the
    path)
  - worker signal semantics upgraded: QUIT graceful stop / TERM/INT
    immediate termination / USR1 log reopen (previously QUIT/TERM/INT
    shared one semantics)
  - cli `-s stop|quit|reopen|reload` (mirrors the ngx_os_signal_process
    signals table); worker_processes (default 1 / auto / <1 errors) +
    pid directive (default logs/nginx.pid relative to prefix)
- **Deviation record**: foreground operation (no daemonize/setsid,
  -d/-g deferred); USR2 binary upgrade, WINCH noaccept deferred; no
  SIGALRM 50ms escalation/KILL (workers respond to TERM immediately);
  QUIT does not drain in-flight connections (deferred to the M9
  streaming phase); reload does not re-initialize error_log (logger
  is a process-level OnceLock); worker_connections not enforced,
  accept_mutex not needed (single-shot chained accept + multiple
  workers sharing the listen fd — kernel io_uring wakeups distribute
  naturally)
- Tests: e2e ×5 (fork counting via pgrep / QUIT / TERM / `-s stop` /
  HUP reload applying new config / USR1 log rotation) + pid ×5 +
  cli/config/log-reopen units + signal mapping ×2 — Linux full suite
  326 passing

## M9 completion record (2026-12-27, session 4 cont.)

- **Benchmarks** (a3fbea6): scripts/bench-m9.sh (one-shot on Linux:
  origin 8081 + two subjects 8082/8083 isomorphic); ab 2.3 load test
  (the wrk/wrk2 route blocked by the security policy on building
  externally cloned repos — Ubuntu official apache2-utils
  substituted, installation recorded appended to the host's
  Desktop/README.md); nginx 1.27.4 built on Linux for comparison.
  **Results: A static small files without keep-alive 98.3% / B
  keep-alive 86.1% / C 1MB large files 83.9% / D proxy 95.5%** (0
  failures); report docs/benchmarks/m9-report.md (gap attribution:
  missing sendfile, hot-connection constant overhead; limitations:
  single-threaded load generator, single runs)
- **User manual** (5cae1bf): docs/user-guide.md — build/command line/
  config structure/full directive reference (four context levels,
  syntax/default/nginx contrast)/error_page semantics/process model
  and signal table/protocol feature scope/deviation-limit table/test
  entry points; sample configs smoke-verified with -t
- **CI completion** (77054d2): scripts/ci.sh five steps (build/test/
  clippy/fmt/release artifact build) + workflow mirror
- **Extra features**:
  - TLS close_notify (5318676): send_close_notify before HttpConn
    Drop + best-effort write (mirrors ngx_ssl_shutdown); rustls
    client IoState::peer_has_closed sticky-flag assertion
  - location matching enhancements (39467bd): `=exact / ^~ / ~regex /
    ~*case-insensitive` (regex crate — PCRE equivalent); find_location
    mirrors the ngx_http_core_find_location algorithm (exact > ^~ >
    first regex in declaration order > longest prefix); nginx-contrast
    parse-time validation (regex locations forbid proxy_pass URI —
    ngx_http_proxy_module 4427-4446 EMERG semantics; alias capture
    variables unsupported errors; invalid regex errors at parse time)
    — units ×5 + e2e ×2
  - HTTP/1.1 pipelining (8044c36): same-segment batched request
    trailing bytes kept in pipeline_buf (three storage points: no
    body / CL surplus / body-phase continuation reads; proxy body_buf
    truncated to CL to prevent pollution) → re-fed on keepalive
    transition (mirrors ngx_http_keepalive_handler); e2e ×2 (two GETs
    in one segment, POST(CL)+GET with upstream body purity
    assertion); deviation: surplus bytes after the chunked terminator
    still dropped
- Test growth: Linux 326 → 336 (http 230 → 240); host-side pure
  logic 179

## Session 46 record (2026-12-31: refactoring program — Phase A: http_server.rs (22.4k lines) → nginx-mirrored module tree (merged PR #44/#45); Phase B: config.rs (5.2k) → config/ subtree + modules/builtin.rs (2.5k) → per-module files (PR #46); branches `refactor/split-http-server` / `refactor/split-config-modules`)

The user approved the refactoring program (2026-12-31) and granted
autonomous execution (no per-step confirmation): nginx-mirrored
module/code organization, low coupling / high cohesion between
functional modules, avoiding large files, more Rust-idiomatic expression
under unchanged functionality, necessary module abstractions, tests
modularized alongside features with high coverage; the rust-code-review
skill checklist serves as supplementary review input. Design + discipline
(goals / bottom lines / baseline inventory / phase plan A–E / slice
workflow & verification matrix) saved in [`refactoring.md`](refactoring.md)
(docs branch, PR #44). Bottom lines: no behavior change (behavior lock =
the existing suite); research before every code change (nginx source +
web search, evidence-recorded); dual-environment verification (dev VM +
demo server).

**Key constraint (found during research, governs the split strategy)**:
`HttpServer` carries ~35 private fields spanning the event core / DNS /
timeout / log / upstream-scheduling / connection-pool / TLS / vhost
domains — Rust privacy (private items visible only in the defining module
and its descendants) keeps `impl HttpServer` methods inside the
http_server module tree. Phase A is therefore **pure code motion inside
the tree**: descendant modules retain full access to the parent's private
items; visibility widens only where tree boundaries require (`pub(super)`
/ `pub(in crate::http_server)`); the external surface is unchanged (only
`HttpServer`/`ServerHandle`/`WORKER_SIGNAL_SET`).

**Slices (each gated: VM workspace suite 803/803 + lib/unittests
dual-mode zero warnings + clippy --all-targets -D warnings + fmt --check)**:

1. Scaffold: http_server.rs → http_server/mod.rs (pure file move; git
   rename 100%).
2. Leaf-domain decomposition (2a): deadline/util/dns/tls/file_io/request
   — six children (~2.1k lines moved).
3. Big-domain decomposition (2b): conn (1,436) / upstream (2,233) /
   fastcgi (1,277) / h2 (3,247). Naming note: the child is named
   `upstream`, not `proxy` — avoids the E0255 collision with mod.rs's
   `use crate::proxy::{self}` alias and stays closer to the
   ngx_http_upstream.c mirror (the proxy module's directive/pure-function
   layer remains crate::proxy).
4. Test wholesale move (3a): the 11,304-line inline `mod tests` →
   http_server/tests/mod.rs (mod.rs 12,374 → 1,073 lines).
5. Test domain split (3b): 12 files (shared harness 885 lines +
   h1/h2/upstream/fastcgi/tls/static_file/filters/timeout/request/
   server/misc) — all 193 tests placed via script-driven classification
   (explicit domain table + helper cross-domain usage analysis +
   shared-references-domain-local promotion).
6. h2 subdirectory subdivision (2c): h2/ (mod 849 types + connection-level
   wiring / stream 1,598 stream lifecycle / upstream 851 upstream relays).
   upstream.rs (2,233) kept as a single file — slightly over the ~2k
   threshold but single-responsibility, mirroring the nginx
   ngx_http_upstream.c (~3.9k lines) precedent (review criterion:
   judgment over line-count thresholds).

**Final shape**: 25 files under http_server/ (largest 2,325 =
tests/upstream.rs); mod.rs 1,071 lines (lifecycle / registration /
dispatch / attach). Zero test-logic changes (the test tree stays a
descendant of http_server — all private-item access preserved); the test
baseline is unchanged at 803 (moved, not added).

**Mechanism & lesson records** (the surgery scripts are local /tmp
tooling, not in the repo): script-driven block extraction (doc/attr/
blank/comment walk-back + brace-matched method ends; trait-impl methods
take no visibility injection — E0449 lesson); per-file import distribution
by need analysis with the **trait-scope trap** (method-call forms are
invisible to name analysis: ToSocketAddrs via `.to_socket_addrs()`,
BufRead via `.read_line()` — twice, fixed per file); dual-mode warning
capture (cargo check lib + test --lib --no-run) separating test-only
imports (moved to test-local use blocks) from truly unused ones (pruned);
E0624 lesson (pub(super) on h2 children is visible only to h2 and
descendants — calls from the http_server grandparent (dispatch/heartbeat)
require `pub(in crate::http_server)`); glob-chain uncertainty → child test
files carry explicit `crate::http_server` surface imports.

**Dual-environment verification (bottom line 3)**: VM — cargo workspace
803/803 (re-run after fmt per slice) + example suite 101/101 on the
refactored binary + demo-site instances restarted (smoke passed); demo
server — latest tree rsync + release rebuild + example suite 101/101 +
demo-site instances QUIT→restart + deploy smoke passed + fresh process
inodes. Redeploy-hygiene lesson (details in local memory, not the repo):
a green suite is not verification of the new binary — check the deploy
exit code and running-process inode freshness (a stale binary can mask a
build failure).

**Phase B (same session, branch `refactor/split-config-modules`,
PR #46)**: config.rs (5,160) → config/ subtree: mod.rs 94 lines
(module doc + visibility-mirrored re-exports — `pub use` vs
`pub(crate) use` per the original visibility, keeping the
crate::config::* paths and the API surface stable + the 6 DEFAULT_*
consts + the tests decl) + error 112 / http 469 / types 590 / server
579 / parse 965 (the design tree gains http.rs — HttpConfig with its
effective-resolution/find lookups is a separate change reason from
the structs); the 66 inline tests → config/tests/ by domain (shared
harness mod 33 + parse 29 / server 8 / http 7 / upstream 14 /
fastcgi 8; child files carry `use super::*` + explicit
crate::config surface imports — the glob-of-glob chain is not relied
upon). modules/builtin.rs (2,483) → 10 per-module files (cf.
ngx_http_*_module.c; `static` via `mod r#static;` — Rust keyword,
rustc file lookup verified) + testkit.rs (cfg(test) shared harness:
the 5 builders, pub-injected) + mod.rs registry assembly
(default_modules/default_registry moved there — the registry-assembly
point, cf. the ngx_modules[] order contract) + 10 struct re-exports
(crate::modules::* stable); the 7 builtin tests stay co-located in
their 4 tested modules (they call the cluster-private handler fns
directly — co-location keeps them private, zero widening; unit tests
follow their source). Mechanism & lesson records: rustfmt wraps long
use groups (surface scans must handle multi-line groups); indented
test-block imports are invisible to column-0 parsers (dedent the
tests-header region only — fn-body-local uses are not hoisted);
`use super::*;` parses with base "super::*" (filter "*" bases or the
glob leaks into rendered imports); duplicate pool entries render
twice → E0252 (dedupe by (base, members)); test-only imports go
test-local (the lib/test dual-mode warning split); comment
false-positives in need-analysis pruned per file; the QUIT-restart
ops lesson (details in local memory, not the repo): signal the MASTER
pid — quitting a worker leaves the master alive, which respawns an
old-binary worker holding the port. Gates per slice: workspace suite
803/803 ×4 + dual-mode zero warnings + clippy --all-targets
-D warnings + fmt. Dual-environment verification passed: VM (example
suite 101/101 + demo-site instances restarted, deploy smoke passed,
fresh inodes) and demo server (deploy exit 0 + suite 101/101 +
demo-site restart + public smoke passed + fresh inodes).

**Next**: Phase C `refactor/split-remaining-large` (§5.4 items,
evidence-driven); the phase plan lives in docs/refactoring.md §6.

## Session 45 record (2026-12-31: external-dependency closure — CI remote verification + demo-suite redeploy on both environments + wrk benchmark unblocked; branch `feat/bench-wrk`)

- **CI remote-ization — verified closed**: GitHub Actions enabled;
  ci.yml runs on every PR and every main push (run history confirmed —
  the session-44 merge run and the PR #40 run green; fmt/test/clippy/
  release jobs + deb artifact).
- **Demo-suite redeploy — both environments on the latest main
  binary** (`23640a3`, session-44 code): every running deployment had
  held a stale (deleted) inode. Server: repo tree rsync'd (documented
  exclusion list) → `example/deploy.sh` full release rebuild + suite
  restart → example suite 101/101. VM: debug+release rebuild →
  deploy.sh suite redeploy → 101/101. All anginx processes verified on
  fresh inodes (no `(deleted)`).
- **wrk benchmark — unblocked + integrated**: the historical blocker
  was building the external git repo; the distro official package
  (Ubuntu noble/universe wrk 4.1.0) needs no such build — installed on
  the VM via apt. `scripts/bench-m9.sh` gained `GEN=wrk` (wrk has no
  per-request-connection mode, so the semantically faithful subset is
  the keep-alive pair B/D; duration-based `-t 4 -c 50 -d 10s/5s` runs;
  wrk-shaped sanity retry + metric parsing) + `ONLY=` scenario filter;
  ab retained as the default full-coverage generator (wrk2 has no
  distro package). Harness defects found by live runs and fixed: the
  empty-`ONLY` membership guard (an empty filter skipped every
  scenario) and the wrk sanity filter (the completion line is
  indented; bounded transient burst timeouts tolerated below 1%).
- **Measurement (3-round medians, VM aarch64 4-CPU, zero failures)**:
  B — wrk 78.7% / ab 74.2% of nginx; D — wrk 89.3% / ab 91.7%; the two
  generators agree within ~4.5pp (the cross-validation goal). A
  single-round ab D reading (48%) was a short-run artifact — the
  medians land in the historical band. wrk's latency columns are
  generator-inflated under the unpinned oversubscription (Little's law
  bounds the tested-side B true average far below the 14ms wrk Avg;
  ab's single-threaded 0.216ms agrees) — the RPS medians are the
  comparison metric. Tables + analysis: the benchmark report's
  session-45 section.
- Workspace unchanged (798 tests — no Rust code changes; the session
  is harness + operations + docs; `sh -n` clean).
- Post-record addendum (same session): a response-delivery diagnosis
  uncovered an anginx deviation — sub_filter replacement applies only
  on the buffered-completion path; the streaming relays (fastcgi h1/h2,
  proxy) bypass the response-filter chain, so the replacement is
  silently skipped where nginx's stateful sub body filter would apply.
  Recorded as a new open ISSUES entry with mechanism evidence and the
  fix direction (extend the three streaming eligibility gates with the
  sub_filter-active check, following the existing gzip-gate precedent).
- Post-record addendum (same session, fix landed): the deviation was
  fixed the same day on branch `fix/subfilter-streaming-gate` — the
  three streaming eligibility gates (`fastcgi_stream_eligible`,
  `h2_fastcgi_stream_eligible`, the proxy inline gate) gained a
  sub_filter-applicability check mirroring the gzip-gate precedent
  (GET + effective subs non-empty + content-type match against
  `sub_filter_types`), so an active replacement routes those
  responses through the buffered path where the filter chain
  applies. The same branch brought `sub_filter_filter` to nginx
  parity on header clearing — an active replacement drops
  Content-Length / Last-Modified / ETag (mirrors
  ngx_http_sub_header_filter), with serialize re-deriving the final
  body length (vendor contrast: nginx's sub module is a stateful body
  filter — `ctx->in` accumulation + the busy tail — applying to
  streaming bodies too; anginx's buffered fallback is the design
  choice, consistent with the existing gzip gate). Tests: +4
  integration (h1 fastcgi streaming shape + sub → buffered /
  replaced / CL derived from the final body / no chunked TE; proxy
  200k streaming shape + sub → replaced; h2c fastcgi streaming shape
  + sub → replaced; red-check — disabling the gate fails the h1 test
  as predicted) + 1 unit (header clearing + replacement applies).
  Workspace 798 → 803; fmt / clippy / full suite green.

## Session 44 record (2026-12-31: FastCGI h2 client support — the last FastCGI v1 residual; the h2 stream task carries the fastcgi backend; branch `feat/h2-fastcgi`)

The FastCGI v1 residual ledger's h2-client item — implemented from
the session-44 design record ([`h2-fastcgi.md`](h2-fastcgi.md)),
re-verified against the vendor source before editing (nginx carries
no protocol-specific FastCGI code — the module is a protocol-agnostic
CONTENT handler on the shared upstream machinery; the h2 side is
entirely ngx_http_v2 + its filter module). One PR, test-driven with
dual-environment (dev VM aarch64 + demo server x86_64) real php-fpm
e2e; workspace 786 → 798, clippy/fmt clean.

- **Backend enum over the stream task** — `H2Up { Proxy(Box<ProxySession>),
  Fastcgi(Box<FastcgiSession>) }` inside the renamed `H2UpstreamStream`:
  the h2 wire plumbing (window gating, lead/pending frames, the
  single-writer client write incl. TLS, park/wake, the failure path,
  the queue continuation) is backend-agnostic and shared; `H2Queued.backend:
  H2Backend` discriminates the queue element (proxy and fastcgi streams
  schedule through the one priority tree, as in nginx); `H2ReqOutcome::Fastcgi`
  + `dispatch_h2` generalize the dispatch path; `spawn_h2_fastcgi_stream`
  mirrors `start_fastcgi`'s assembly (config-validated targets — no DNS /
  no retry; keep_conn pool reuse with the liveness probe; an oversized
  parameter list → the 500 preset).
- **Relay parity** — `on_h2_read_fastcgi` mirrors the HTTP/1
  `on_fastcgi_read` inside the h2 wire machinery: the scanner feed +
  the END_REQUEST latch; the streaming relay (`HeadParser`-driven start
  incl. the php-fpm `Status:`-shape inference; `fastcgi_stream_advance`
  reused as-is — the END_REQUEST-keyed termination + the
  framing-completion safety valve); the buffered accumulation
  (whole-arrival / gzip-eligible / no-body / 0.9) assembling + running
  the filter chain + emitting through the same gated funnel via a
  synthetic Length state. The eligibility gates adapt to the stream-task
  context (the gzip gate resolves server/loc through the shared
  indices + the request host/uri — the `h2_intercept_hit` resolution).
- **h2 wire rules** — the HEADERS carry the filtered response headers
  + the connection-specific five removed, names lowercased;
  `Content-Length` rides only for a Length framing (TE never — the
  nginx chunked filter never runs under h2 either); the DATA is
  window-gated through the shared funnel (park/wake on exhausted
  credit; END_STREAM rides the last chunk); a premature close with
  the headers sent → RST_STREAM; a pre-HEADERS failure → the error
  frame page.
- **Pooling + EAGAIN parity** — `fastcgi_keep_conn` pooling engages at
  the h2 completion (the clean-END_REQUEST gate; a failed stream never
  pools); the upstream request-write EAGAIN now retries via POLLOUT
  (`H2Op::UpstreamWriteWait`) — fixing the latent 502 of the h2 proxy
  upstream write (the HTTP/1 paths already retried; the ledger row
  records the riding fix).
- **Build findings** — two first-cut defects, located with temporary
  traces (removed before merge per the CI-flake discipline): the
  missing scanner feed in the buffered accumulation period (every
  request failed 502 at EOF — the stream never saw END_REQUEST) and
  the streaming-start ordering (the stream state must be set before
  the first advance — the advance reads it).

Tests: 12 new integrations (basic + params incl. SERVER_PROTOCOL=
HTTP/2.0, the `Status:`-shape 404 inference, the streamed large body
exact, POST STDIN, keep_conn pooling, gzip buffered, upstream failure
502, premature close RST, the window boundary at the credit, queued
streams serialization, the mixed proxy+fastcgi queue, no-body 204).
Dual-environment live e2e against real php-fpm (dev VM aarch64 + demo
server x86_64, scratch instances — the running demo deployments
untouched): h2c exact streaming bodies, the 404 inference, the gzip
fallback (compressed + decompressed exact), pooling observable (one
responder connection reused across two requests), incremental delivery
(the 1s inter-chunk gap), multiplexed requests (connection reuse
across two URLs), POST/STDIN + SERVER_PROTOCOL=HTTP/2.0.

The FastCGI v1 scope residuals are now fully closed. Remaining open
(ISSUES ledger): the B/D hot-path residual (perf-profile-driven);
external dependencies (demo server redeploy on the latest main, CI
remote verification, wrk benchmarks) unchanged.

## Session 43 record (2026-12-31: FastCGI streaming relay (residual C1) — incremental response relay mirroring the proxy relay; branch `feat/fastcgi-streaming`)

The FastCGI residual ledger's streaming-relay item — implemented from
the session-42 design record ([`fastcgi-streaming.md`](fastcgi-streaming.md),
§8 the implementation record), re-verified against the vendor source
before editing. One PR, test-driven with dual-environment (dev VM
aarch64 + demo server x86_64) real php-fpm e2e; workspace 770 → 786,
clippy/fmt clean.

- **Incremental head parse (`HeadParser`, fastcgi.rs)** — parses the
  response head over the growing STDOUT stream: first-line
  classification (the status line is optional — discriminator: the
  `HTTP/` prefix at 5 bytes or the first LF), the byte-wise
  status-line validator (the early-502 property), the blank-line scan
  and the one-shot strict block parse. Equivalence guards over the
  shared lenient parser: strict colon-separator pre-validation
  (mirrors `assemble_response`'s MalformedHeader) + a monotonic
  failure latch (test-exposed non-idempotence: the destructive
  `Status:` strip). The status inference mirrors the buffered path
  (status line → `Status:` → Location→302 → 200); `body_framing`
  decides the relay framing.
- **Streaming relay (http_server.rs)** — mirrors the proxy relay:
  `FastcgiStreamState` on `FastcgiSession` +
  `ConnState::FastcgiStreaming` (dispatch / write-wait resume
  wiring); the eligibility gate (framing carries bytes + non-0.9 +
  `fastcgi_gzip_applies` — gzip-eligible responses take the buffered
  path, the relay bypasses the compression filter chain); the
  streaming transition builds the client head (filtered headers +
  the canonical TE/CL push) and relays the first batch; the
  ping-pong write/read cycle; `on_fastcgi_stream_write` (EAGAIN →
  POLLOUT; partial → resubmit; complete → re-arm or finalize).
- **Termination semantics** — END_REQUEST delimits the response (an
  until-close-style body ends at END_REQUEST, not socket EOF — pooled
  connections never EOF; a truncated Content-Length body ends at
  END_REQUEST — buffered-path equivalence). The framing-completion
  safety valve: a length-satisfied / chunked-terminating body
  finalizes without waiting for a lagging END_REQUEST (the nginx copy
  loop's equivalence — avoids a client hang on a dead responder); a
  chunked decoder left incomplete at END_REQUEST → close. Mid-stream
  errors / premature close → connection close (headers already sent).
- **keep_conn pooling at stream finalize** — the fd returns to the
  pool on a clean END_REQUEST (the gate mirrors the buffered path's
  pooling); a framing-complete finalize without END_REQUEST closes
  the fd instead.
- **Vendor re-check finding** — nginx's `ngx_http_parse_header_line`
  ignores `HTTP/` status lines on upstream responses (the IIS special
  case → `sw_ignore_line`); nginx's FastCGI status comes solely from
  the `Status:` header / the inference. anginx's buffered path extends
  the vendor (the status line is honored) — the streaming head parse
  mirrors anginx's buffered inference, keeping the two paths
  equivalent on any stream.

Tests: 7 head-parse units (both status forms + inference/framing +
the assemble-equivalence corpus across feed chunkings + errors +
incomplete heads + split lines/idempotence); 9 streaming integrations
(large until-close / chunked-app / Status-header shapes, premature
close, malformed head, the gzip gate, keep_conn pooling at finalize,
partial-write session survival, incremental delivery under a
responder pause). Dual-environment live e2e against real php-fpm (VM
aarch64 + demo server x86_64): streaming chunked re-framing + exact
bodies, keep_conn pooling/reuse (the pooled connection observable via
the responder-side established-connection count), the gzip-eligible
buffered fallback (compressed), the `Status:`-header 404 inference,
incremental delivery (the first chunk readable before a 1s responder
pause). The server side ran a scratch instance (the running demo
deployment untouched — the redeploy stays an external-dependency
item).

Remaining open (ISSUES ledger): the FastCGI v1 scope residual — h2
clients (h2 + fastcgi → 501) — and the B/D hot-path residual
(perf-profile-driven); external dependencies (demo server redeploy on
the latest main, CI remote verification, wrk benchmarks) unchanged.

## Session 42 record (2026-12-31: FastCGI keepalive — `fastcgi_keep_conn` + the responder connection pool (single-target reuse); branch `feat/fastcgi-keepalive`)

The FastCGI residual ledger's upstream-keepalive-pool item, worked
through after deep research (the vendor source + the FastCGI spec
rev. 1.4). One PR, test-driven with dual-environment (dev VM aarch64
+ demo server x86_64) real php-fpm e2e; workspace 765 → 770,
clippy/fmt clean.

- **`fastcgi_keep_conn` directive** (server/location levels — location
  overrides server, mirroring the vendor's keep_conn conf-flag
  inheritance): sets the FCGI_KEEP_CONN flag in BEGIN_REQUEST (cf. the
  vendor's `flcf->keep_conn` → flag, ngx_http_fastcgi_module) so the
  responder keeps the connection alive after the response.
- **Responder connection pool** (`fastcgi_pool`, keyed by a
  target-identifier string `tcp:host:port` / `unix:/path` — a
  single-target pass has no host/port pair, unlike the proxy's
  `(host, port)` pool): on a clean END_REQUEST the connection returns
  to the pool (cf. the keepalive module — only a cleanly completed
  exchange is cached) instead of closing; the next request pops it —
  skipping the connect phase — and resends the request opening. A
  fixed per-target capacity bound (`FASTCGI_POOL_CAP`); the server
  shutdown closes the pooled fds.
- **Liveness probe before reuse**: a pooled connection the responder
  closed while idle is caught by a `MSG_PEEK` non-blocking read
  (EAGAIN → alive; EOF/error → stale → dropped for a fresh socket).
  This sidesteps any stale-reconnect request-resend ambiguity — an
  alternative to nginx's retry-a-stale-cached-peer (ngx_http_upstream_
  next's peer.cached bump), chosen because a single-target resend has
  no idempotency guard and probing up front never reuses a dead
  socket.
- **Enhancement over nginx**: nginx reserves cross-request connection
  caching for upstream groups declaring `keepalive N`
  (ngx_http_upstream_keepalive_module); a single-target `fastcgi_pass`
  opens a fresh connection per request there even with the flag set.
  anginx extends the pooling to single-target passes (mirroring its
  proxy pool), so `fastcgi_keep_conn` enables real reuse — recorded as
  a deliberate deviation (user-guide §8 / the architecture ADR).

Tests: `fastcgi_keep_conn_parse_and_inheritance` (parse + inheritance
+ unset), `build_request_keep_conn_flag` (the flag set/clear),
`fastcgi_conn_alive_probe` (socketpair: idle alive / peer-closed
stale), `fastcgi_keep_conn_reuses_connection` (a keep-alive-aware
fake responder counts ONE connection serving TWO requests) +
`fastcgi_no_keep_conn_opens_fresh_connection` (negative control: TWO
connections). Dual-environment live e2e against real php-fpm:
`fastcgi_keep_conn on` → three sequential requests all 200 + the
script marker over ONE persistent responder connection (the same
ephemeral port throughout — reuse observed via `ss`); the negative
control (`fastcgi_keep_conn off`) → no lingering connection (closed
per request).

Remaining open (ISSUES ledger): the FastCGI v1 scope residuals —
streaming relay (design recorded this session in
[`fastcgi-streaming.md`](fastcgi-streaming.md); implementation deferred
to a fresh session per user decision), h2 clients — and the B/D hot-path
residual (perf-profile-driven); external dependencies (demo server
redeploy on the latest main, CI remote verification, wrk benchmarks)
unchanged.

## Session 41 record (2026-12-31: reload listen-set fix + fork-test hang root-cause + virtual-host listener scoping + FastCGI module completions — `fastcgi_index` / per-phase timeouts / variable params / unix-socket targets; PRs #29–#35)

Seven PRs across three themes, each test-driven with dual-environment
(dev VM + demo server) real php-fpm e2e where applicable; workspace
746 → 765, clippy/fmt clean throughout. Per-item details live in the
ISSUES ledger (Fixed table); the arc:

- **Process/reload hygiene (PR #29 `fix/reload-listen-set`, PR #30
  `fix/test-process-hygiene`)**: the HUP reload failed with
  EADDRINUSE when the listen-address set changed (any set change
  rebound every address while the old generation still held the
  unchanged ones) — fixed with per-socket incremental fd reuse
  mirroring ngx_init_cycle's listening-socket handling
  (`Listener::detach` ownership hand-over; the old vec dropped before
  the new generation forks to prevent an fd leak into the new fd
  table). The fork-test hang (a 36-minute suite stall + the CI
  flakes) was root-caused: `assert!(pid > 0)` preceded the child
  branch in all four fork tests, so every child (pid==0) panicked
  before reaching `_exit`; the panic path (stdio/malloc locks) runs
  in a forked child of a multi-threaded binary where fork snapshots
  locks held by sibling threads — a child blocking on a snapshotted
  lock never dies. Fix: the child branch runs a bare `libc::_exit`
  before any other statement; plus the master_e2e `Env` gained a
  `Drop` (QUIT-first cleanup) so a panicking test no longer leaks its
  instance.
- **Virtual-host listener scoping (PR #31 `fix/sni-listener-scope`)**:
  name matching was global — any server's `server_name`/SNI could
  capture connections arriving on another listener. nginx scopes both
  searches to the listening socket's `addr_conf->virtual_names`; fixed
  with per-listener server groups (`compute_listener_groups` +
  `find_server_in_group`) + `strip_host_port` (cf.
  ngx_http_validate_host's colon truncation, applied to matching and
  `$host`). Three pre-existing tests had cemented the hijack behavior
  (`:0` per server split them onto independent listeners) — rewritten
  to the intended shared-listener topology with negative controls.
- **FastCGI module completions (PR #32 `feat/fastcgi-index`, PR #33
  `feat/fastcgi-timeouts`, PR #34 `feat/fastcgi-param-variables`,
  PR #35 `feat/fastcgi-unix-target`)**: the v1-scope residuals worked
  through the ledger — `fastcgi_index` (the trailing-`/` script
  append, cf. the vendor's `$fastcgi_script_name`), the
  `fastcgi_connect/send/read_timeout` per-phase directives (mirror
  the proxy trio's merge semantics; 60s defaults), variable
  `fastcgi_param` values (request-time expansion via the existing
  `variables::expand`, config-time unknown-variable rejection), and
  unix-socket `fastcgi_pass` targets (`FastcgiTarget` enum +
  `to_sockaddr_unix` AF_UNIX connect through the family-agnostic
  io_uring pipeline).

Cross-cutting learnings recorded: the fork lock-snapshot mechanism
(above); the squash-merge commit subject gets the PR reference
appended by the merge — branch commit subjects must omit `(#N)` (a
doubled reference resulted from amending it in on PR #33); `c_char`
signedness varies by target (i8 on x86_64, u8 on aarch64) so
cross-architecture raw-pointer copies must use `.cast()` rather than
an `as` cast (which clippy flags as a same-type no-op on one arch);
and the background-task timeout discipline (bounded waits / periodic
checks — never passive waiting).

Remaining open (ISSUES ledger): the FastCGI v1 scope residuals —
streaming relay, upstream keepalive pool, h2 clients — and the B/D
hot-path residual (perf-profile-driven); external dependencies (demo
server redeploy on the latest main, CI remote verification, wrk
benchmarks) unchanged.

## Session 40 record (2026-12-30: FastCGI module (形态B) — full protocol layer + split_path_info, real php-fpm e2e verified; demo site deployed in the dev VM; branch `feat/fastcgi-module`)

> Trigger: user directives — "搜索PHP的相关网站，可部署anginx用于demo的网站。" then the form-B choice: develop the FastCGI module on a new branch, verify fully, then create the PR and merge; the complete website stays out of git — deploy/run on the server, keep a local copy for quick local testing. (The demo website's identity is kept out of the repo per the demo-content discipline.)

### Research → decision

- anginx had no FastCGI client; two demo forms were presented — A (proxy to an external PHP HTTP server) vs B (native FastCGI module against php-fpm). The user chose **B + the complete website**.

### FastCGI module (LANDED)

- `crates/ngx-http/src/fastcgi.rs` — the protocol layer (cf. the FastCGI spec rev 1.4 + ngx_http_fastcgi_module): 8-byte record framing (65535 content cap, NV length encoding, 8-byte padding), `build_request` (BEGIN_REQUEST role=RESPONDER + PARAMS + empty-PARAMS terminator + STDIN 32KiB chunks + empty-STDIN terminator — cf. ngx_http_fastcgi_send_request), `RecordScanner` (incremental STDOUT/STDERR/END_REQUEST; the END_REQUEST payload accumulates across feeds; version≠1 → protocol error), `assemble_response` (optional status line; inference status line → `Status:` header → Location→302 → 200; the `Status` header is always hidden from the client — cf. ngx_http_fastcgi_hide_headers).
- Directives: `fastcgi_pass` (IP literal, no URI part), `fastcgi_param` (literal values), `fastcgi_split_path_info` (regex; cf. ngx_http_fastcgi_split — capture 1 = script, capture 2 = path info, non-match keeps the whole URI) — server + location contexts; `FastcgiConf { pass, params, split }` + `effective_*` inheritance (location overrides server; params concatenate server++location).
- `FastcgiModule` registered between proxy and concat; the CONTENT handler produces a `FastcgiPlan`; `accepts_any_method_for` true when a pass is configured.
- Pipeline: a dedicated `FastcgiSession` slab state machine (Connecting → Sending → Reading) mirrors `ProxySession` — own `DeadlineKind` entries (FastcgiConnect/Send/Read), fixed 60s per-phase timeouts, the ≤64KiB synchronous write fast path with async fallback, STDERR → error log ("FastCGI sent in stderr"), completion → assemble → the response filter chain (gzip applies to buffered FastCGI bodies) → LOG → apply. h2 + fastcgi → 501 (the h2 stream-task architecture carries its own upstream state machine — deferred, ledger open row).

### Wire quirk found in e2e (fixed — ledger row added)

- php-fpm 8.3 sends the response status as a `Status:` header, **not** a status line; the first assembler inferred 200 and leaked the header to the client (missing script → 200 instead of 404). Fixed: the header is extracted before inference, parsed (malformed → 502) and always hidden. Verified live: missing.php → 404 + "File not found." body passthrough.

### split_path_info (required by the demo site)

- The demo site's non-rewrite URLs (`/index.php/about`) need the URI split into script + PATH_INFO. Implemented per the vendor semantics; integration test + live e2e (SCRIPT_NAME/PATH_INFO/PATH_TRANSLATED/DOCUMENT_URI/REQUEST_URI/QUERY_STRING all verified against a real php-fpm).

### Verification

- workspace **722 → 746** (13 protocol unit tests + 7 integration tests + 4 config parse tests); clippy zero warnings; fmt clean; comment-language self-checks 0.
- Real php-fpm e2e in the dev VM (php-fpm 8.3.6, TCP pool 127.0.0.1:9000; anginx debug binary on :18099): GET/query/POST param sets exact (method/script/uri/query/host/gateway=CGI/1.1/software=anginx/0.1.0), 404 passthrough, split path info, multi-chunk responses.

### Demo site deployment (NOT in git — VM + server)

- Local copy kept on the host (outside the repo) for quick testing; VM deploy dir (copied from the host copy; the app's `usr/` + root dir www-data-owned for the config file / the SQLite db / uploads).
- php-fpm under systemd (TCP pool 127.0.0.1:9000; php-mbstring + php-sqlite3 installed); the manual instance was retired to avoid the port conflict.
- anginx config: `listen 18098`; `location = /` with SCRIPT_FILENAME/SCRIPT_NAME param overrides (php-fpm takes the **last** duplicate param — verified empirically); `location ~ ^(.+\.php)(/.*)?$` + `fastcgi_split_path_info` + `fastcgi_pass`.
- Install wizard automated with three curl POSTs (step=1 env check → step=2 Pdo_SQLite/dbFile → step=3 admin account): the app config + SQLite db written; demo admin credentials created (admin / a session-local demo password — not the user's real credentials).
- Site verified through anginx: homepage `/` (200 via the `location = /` override), `/index.php`, post `/index.php/archives/1/` (content ✓), page `/index.php/start-page.html`, category/author/monthly-archive URLs, RSS/Atom feeds (correct content-types), xmlrpc endpoint, admin `/admin/login.php` (200), the login flow (3/3 fresh cycles reproducible), console pages (write-post/manage-posts/index → 200), theme CSS static serving, themed 404.
- **Admin first-login quirk (app-level, not anginx)**: the demo app's console needs two login cycles after install — an application-internal column-timing quirk; the mechanism details stay out of git per the demo-content discipline (kept in local memory only). Workaround applied on both deployments: log in twice.
- One-off post-page 404 right after the wizard (server only): the first `/index.php/archives/1/` fetch in the post-install loop returned a themed 404 (4103B); every subsequent fetch (5+) returned 200 with the post content — not reproducible since; suspected transient read timing right after the install commit. Monitoring only.

### Server deployment (the demo server)

- **anginx demo redeployed on the merged main (PR #25)**: rsync (excluding `target/`, `.git/`, `vendor/nginx-1.27.4/objs/`, `example/bench/run/`, `example/run/` and the local helper files) → native x86_64 release build → `example/deploy.sh`. Suite **101/101**; QUIT drain **PASS** (2 held idle h1 conns closed with clean EOF ~1.7s, "closed 2 idle connections → worker exiting (drained)" in the same second); liveness: h1 18080/18081 + alt-Host 18080 + TLS-h2 18443 + h2c 18080 + API proxy all 200. The previous session's bench leftovers (bench anginx/nginx/python) were stopped before the redeploy.
- Deploy-process lesson: the first attempt died with "listen error: Address already in use" — the rsync `--delete` had synced the host's `example/run/` over the server's runtime state, removing `run/nginx.pid` so deploy.sh's stop step found nothing to stop; the stale master kept the ports. Fixed by excluding `example/run/` from the sync + quitting the stale master manually (redeploy then clean).
- **Demo site deployed on the server** (not in git): deploy dir rsynced from the host copy, php-fpm switched to the TCP pool `127.0.0.1:9000` (from the unix socket), `usr/` + the root dir www-data-owned; anginx instance on 18098 (`location = /` param override + regex location + split). Wizard automated (3 POSTs); full verification through anginx: homepage, post page (content ✓), page, category/author/month, RSS/Atom, xmlrpc, theme CSS, themed 404, admin login + console (dashboard/write-post/manage-posts/profile all 200 after the documented first-login workaround).
- Public reachability: the security group opens 18080/18081/18085 only — 18098 (and 18443) time out from outside; exposing the demo publicly requires opening TCP 18098 in the cloud console (user decision — no console access from here).

### Status & next

- 形态B closed: the module is implemented, tested (24 new) and e2e-verified against real php-fpm and a complete demo site; PR #25 merged; the server runs the new main with the demo suite + drain + liveness verified and the demo site deployed. Residuals are tracked in the ledger open row (streaming relay, keepalive pool, timeout directives, unix sockets, fastcgi_index, variable params, h2).

## Session 39 record (2026-12-30: example data-volume test expansion — three real defects surfaced by the new tests fixed (h2 stream-window replenish / chunked body limit basis / gzip on proxied responses); branch `feat/example-data-volume-tests`)

> Trigger: user directive — "整理分析example，基于当前项目的功能特性补充测试功能。增加API有数据量的测试。你也可以增加认为有用的测试或功能。" (analyze the example site, expand its test coverage per the current feature set; add API data-volume tests; anything else deemed useful is welcome).

### Example analysis

- The suite stood at 88 assertions (groups A–I); the proxy data path was thin on volume — request/response bodies of a few bytes plus the 5×1KiB chunked demo. Untested at volume: the h2 window-relay path (the area just fixed in session 38), large request bodies (CL / chunked / h2 DATA), the client_max_body_size boundary, h2 multiplexing, concurrent large downloads.

### Expansion (LANDED)

- **Backend** (`example/backend/api.py`): `/api/data?bytes=N&format=bin|json&chunked=1` — a deterministic bulk-payload endpoint (bin: 0..255 byte cycle, octet-stream; json: printable-cycle pad; chunked: 64KiB frames). The test side regenerates the identical pattern with the same formula for sha256 comparison.
- **test.sh group J** (13 new assertions → 101 total): 1MiB proxied-response sha256 over h1 / h2c / TLS-h2; 256KiB chunked over h2c; gzip on a large proxied JSON (announce + `--compressed` roundtrip); 1MiB request bodies (h1 CL / h1 chunked / h2c DATA → `body_len` intact); client_max_body_size boundary (exactly 64k → 200; 64k+1 → 413 — strict greater-than semantics); concurrent 4×1MiB downloads (sendfile/splice under parallelism); h2 multiplexing (one curl invocation, 8 URLs multiplexed as concurrent streams on a single connection; each URL carries its own `-o /dev/null` — a single global `-o` only applies to the first transfer).
- **README (EN/zh)**: feature-map rows + assertion counts + groups A–J.

### Defects surfaced by the new tests (all fixed — ledger rows added)

1. **h2 stream-level receive window never replenished** — the server acked consumed request DATA only at the connection level (sid=0 WINDOW_UPDATE); a peer uploading more than 65535 bytes per stream stalled forever (the 1MiB h2c POST deadlocked until timeout — empty response). Fix: per-stream `pending_stream_wu` accumulation in `on_data` + a batched flush at feed end (streams closed within the batch are skipped — RFC §6.9); the local stream window is raised in step (mirroring the connection-level pattern). Unit test `stream_recv_window_replenish`.
2. **chunked request-body limit measured against the raw encoded buffer** — nginx applies client_max_body_size to the **decoded** total per parsed chunk (ngx_http_request_body.c); chunk-framing overhead made a body exactly filling the limit a 413 (the 1MiB chunked upload). Fix: `chunked::decoded_upto` replaces the raw check; the raw buffer keeps a safety bound (6×limit + 64 — worst-case 1-byte-chunk framing) against unbounded accumulation. Tests: `decoded_upto_counts_complete_chunks_only` + `chunked_request_at_limit_ok`.
3. **gzip never applied to proxied responses** — the buffered proxy completion (`finish_proxy`) bypassed the response-filter chain, and the streaming relay bypassed it too. Fix: (i) the streaming eligibility gate skips gzip-eligible responses (`proxy_gzip_applies`) so they take the buffered path where the filter compresses the whole body; (ii) `finish_proxy` runs the filter chain before the LOG phase; (iii) `gzip_filter` clears Content-Length / Transfer-Encoding on successful compression. Remaining deviation: the h1/h2 streaming relays still bypass the filter chain for non-gzip-eligible responses (consistent with the documented streaming/gzip mutual exclusion).

### Verification

- workspace **722/722** (719 → 722); clippy zero warnings; fmt clean; comment-language self-checks 0.
- example suite **101/101** on the colima VM (88 → 101) — every group-J assertion green, including the three defect regressions end-to-end.

### Status & next

- The example data-volume coverage is closed. The B/D residual remains the only open ledger item (perf-profile-driven, deferred); external deps unchanged (CI remote-ization, wrk benchmark).

## Session 38 record (2026-12-30: CI h2 window-test flake — root-caused and fixed: the client's early stream WINDOW_UPDATEs were dropped at the lazily-created stream-window entry; branch `fix/h2-window-flake`)

> Trigger: user directive — "远程合并有CI错误，修复它" (the merged PRs' CI kept failing ~50 % of runs on `h2_proxy_large_response_respects_window`: curl exit 28 after 20 s with "65536 out of 200000 bytes received"; never on the dev VM).

### Diagnosis campaign (temporary workflow, removed before merge)

- **Load modes** (CI runner: kernel 7.0 x86_64, curl 8.18/nghttp2 1.68, 4 cores): Mode 1 single test without load — 0/15 fail; Mode 2 with 3 busy-spinners — 7–9/10 fail with the identical signature; Mode 3 full suite ×2 — 0/2. The dev VM (kernel 6.8 aarch64, curl 8.5) never fails, even under 1-core starvation.
- **Mode 4 — OS-level stall snapshots** (ss queues, per-thread wchan, curl child state, twice per round): the server was parked **correctly** (exactly one window emitted; the upstream socket held 121856 unread bytes — the correct backpressure of a parked relay; the backend had finished and closed); curl sat idle in `poll()`; **no WINDOW_UPDATE was ever on the wire** (both h2 sockets' queues empty at t=5 s and t=12 s — a permanent deadlock, not a slow phase).
- **First fix attempt (kept, not the mechanism)**: EAGAIN→POLLOUT retry parity over the four async write paths (ngx_retry_write semantics — the relay write was never dropped on a transient EAGAIN) + the park-decision credit re-check (`h2_resume_or_park`). Correct nginx alignment, 3 socket-pressure regression tests, but the CI failure rate was unchanged (7–9/10) — the mechanism was elsewhere.
- **Second attempt (disproven, reverted)**: the test's curl output moved to a temp file (`-o`) to rule out stdout-pipe backpressure — Mode 2 still failed 7/10 with the identical signature.
- **Root cause — server-side env-gated trace** (temporary instrumentation, removed before merge): curl ≥ 8.16 replenishes its stream receive window **at stream setup** — two stream-level WINDOW_UPDATEs (+10420225 each, up to the 10 MB target) ride in the same frame batch as the opening HEADERS — while anginx created the `send_windows` entry lazily at dispatch time (after the feed's frame processing). Both updates hit the unknown-stream path and were **dropped** (RFC §6.9). The client's desired-window cache sits at the target → it never sends another; the server's stream window stays at the SETTINGS-declared 65536 → after emitting exactly one window (65536 bytes — the reported count; the connection window was already replenished huge by curl's stream-0 update) the relay parks at truth 0 and waits forever. The trace also caught the tail: curl's nghttp2 RSTs the stream (its receive-window accounting sees the 65536-byte emission as an overrun of the 65535 default) → the entry vanishes → the sync's `initial_window` fallback fires a spurious wake whose NOP is dropped by the abort check — harmless (it reaps the dead parked task), kept as-is.
- **Why the VM never fails**: curl 8.5 declares a 10 MB initial window in SETTINGS — the whole 200 KB response fits in one window; the relay never parks.

### Fix (LANDED)

- `on_headers` creates the stream-window entry at stream open (`or_insert(initial_window)`) — from that point the stream is known, so update deltas land on arrival; genuinely unknown streams are still dropped (RFC §6.9, nginx-consistent). The dispatch-time `ensure_stream_window` degrades to a no-op and is kept.
- Verified: CI load repro (3 spinners) went from 7–9/10 failures to **0/5**, with the trace showing both WUs landing (`表项存在=true`, stream window 65536 → 10485761 → 20905986 — the full body flows in one window).

### Verification

- New regression test `early_stream_window_update_lands_at_open` (same-batch HEADERS+WU lands; unknown-stream WU still dropped) — **negative control verified** (fails with the fix disabled).
- The 3 socket-pressure tests from the first attempt kept (h2 relay / h1 proxy stream / h1 static — 600 KB with the client holding its read side).
- workspace **719/719** (715 → 719); clippy zero; fmt clean; comment-language self-checks 0. The diagnostic workflow and all trace instrumentation removed before merge.

### Status & next

- The CI flake is closed (ledger row added, fixed). The B/D residual remains the only open ledger item (perf-profile-driven, deferred).

## Session 37 record (2026-12-30: ledger tail — gzip flake observation closed (not reproducible) + static-file open-first restructure (B st −7.1% / total −5.1%); branch `perf/bd-open-first-file-path`)

> Trigger: user directive — "先继续开发剩余的台账余留两项，开发完后创建PR后合并。然后服务器上用最新的main分支重新部署跑套件+排干验证。" (develop the two remaining ISSUES ledger-tail items; PR+merge; then redeploy the demo server from main + run the suite + drain verification). Tail items: (1) the gzip flake observation (session 32), (2) the B/D hot-path residual.

### Item 1 — gzip flake observation closed (not reproducible)

- 10 consecutive full-suite parallel rounds (713/713 each — the pre-session-37 baseline): `gzip_multi_chunk_and_206_skip` green in every round.
- The test code reviewed in the same pass — deterministic by construction (`Connection: close`, synchronous reads, no sleep/timing assumptions, an isolated temp root) — no mechanism to harden against. Ledger row moved open → closed (the session-32 one-off remains the only observation; capture the assertion detail if it ever recurs).

### Item 2 — B/D residual: measurement first

- **Reference comparison** (new `bench_ref.sh` — anginx vs the same-VM vendor nginx, 8 interleaved server-bound pairs, K=4): anginx 9.262 vs nginx 7.150 µs/req total (**+29.5%**; ut +0.94 / st +1.24) — the residual split user-side + kernel-side, consistent with the ledger's estimate.
- **strace inventories** (40k requests per side, `strace -c -f`): anginx 5.3 syscalls/req (statx + openat + pread64 + close + write + amortized io_uring_enter 0.048) vs nginx 6.4 (recvfrom + writev + openat + fstat + pread64 + close + amortized epoll_pwait 0.047) — anginx makes **fewer** syscalls yet burns more st; the shape difference: statx(path) + openat(path) = **two full path walks** vs nginx's openat + fstat = one walk (the fstat needs no resolution).

### Item 2 — open-first restructure (LANDED)

- `serve_path` opens first (`O_RDONLY|O_NONBLOCK` — the non-blocking flag preserves the former stat-probe behavior for FIFOs, which never blocked; inert for regular files) and `libc::fstat` on the handle supplies type/size/mtime (std's `File::metadata` goes through statx(AT_EMPTY_PATH) — fstat is the nginx shape and the cheaper equivalent). New `FileAttrs` helpers (`fstat_attrs` / `path_attrs`); the failing open/fstat folds into the former path-stat probe, so the observable branch structure is preserved (an unreadable directory still takes the directory branch).
- **The handle rides the response**: `StreamedFile.fh: Option<File>` (manual `Clone` drops the fd — consumers fall back to the path); every consumer reads through it — the sync fast path (`read_at_all`, sharing the short-read loop), `start_file_stream` (ownership transfer via `mem::forget`; FileSess keeps the libc::close discipline), `materialize` (h2 — changed from clone to take), sub_filter. Net effect: **one openat + one path walk per request** (was statx + openat = two walks).
- **Mechanism verified** (targeted strace + inventory on the new binary): per request = openat(hello.txt, O_NONBLOCK) + fstat + pread64 + close + write; the statx probe eliminated; a single openat.
- **Measured** (`bench3.sh b 12 400000 4` — 12 interleaved pairs): ut 3.300 → 3.300 (flat, +0.0%), st 6.000 → 5.575 (**−7.1%**), total 9.337 → 8.863 (**−5.1%**); **12/12 pairs consistent** (the new total lower in every pair); RPS 259k → 273k. The gap to nginx narrowed: total +29.5% → **+24%** (st +1.24 → +0.74µs; ut +1.03µs).
- The residual is now characterized: ~1.0µs ut-side user-space constants + ~0.7µs st-side ring structure — perf-profile-driven work, deferred (ledger row stays open, updated).

### Verification

- 2 new unit tests (`serve_path_carries_open_handle` — handle carry + directory release + 404; `materialize_uses_carried_handle`); workspace **715/715** (713 → 715); clippy zero; fmt clean; comment-language self-checks 0.
- Behavior preserved: the full static/gzip/Range/sub_filter test surface green (404/403/301/304/412/416/206 branches identical; the fallback keeps the stat-based branch structure on open failure).

### Status & next

- Both ledger-tail items processed: the gzip observation closed (not reproducible), the B/D entry advanced (open-first landed; residual re-characterized).
- The demo-server redeploy (the directive's final step) completed in the same session: the server synced from main (55b87d0 — runtime dirs/certs/vendor objs excluded per the rsync discipline), rebuilt + started on-server (x86_64 native cargo), the feature suite **88/88 passed**, and the QUIT-drain verification passed — the master exited 0.2 s after QUIT while holding one idle h2-over-TLS connection (the browser-keepalive shape that used to hang the drain) plus two idle h1 keep-alive connections, with no leftover processes. The demo was restarted afterwards (http/tls/h2 all 200).

## Session 36 record (2026-12-30: allocation-free serialize rewrite retry — landed under the server-bound protocol; branch `perf/serialize-rewrite-retry`)

> Trigger: user directive — "继续解决存在的ISSUES任务，全部完成。你自己推送提PR合并。" (resolve every remaining ISSUES ledger entry; push/PR/merge authorized per task). Batch item #6 — the last one (items #1-#5 landed as sessions 31-35 / PR #14-#18).

### Implementation

- `HttpResponse::serialize` rewritten from the per-line `format!`/`to_string` path to direct byte writes (cf. nginx writing headers into a preallocated buffer — ngx_http_write_filter / ngx_http_header_filter): compile-time `SERVER_STR` const, `push_dec`/`push_dec_padded` decimal writers (counted padding — the session-25 OOM lesson), a buffer-writing `write_http_date` (civil-from-days mirror of the old `"{}, {:02} {} {:04} ..."` format); `format_http_date` delegates to the same writer — single source, output bytes identical.
- Re-implemented from scratch (the session-25 branch is unrecoverable — deleted, working tree discarded); the design reconstructed from the session-25/26 ledger records.

### Measurement (server-bound protocol, B-class)

- Campaign: `bench3.sh b 12 400000 4` — 12 interleaved pairs, K=4 parallel ab instances (server-bound), 400k requests per run, warm 20000, metric = worker utime+stime delta over the run / complete requests (µs/req from /proc/pid/stat, master excluded).
- Results (medians): ut 4.387 → 3.275 (**−25.4%**), st 6.188 → 5.975 (**−3.4%** — flat, no pacing-churn penalty), total 10.675 → 9.275 (**−13.1%**); **12/12 pairs consistent** (the new total lower in every pair); RPS 235k → 262k (+11.5%).
- The ut win (−1.1µs/req) matches the ledger's serialize-fat arithmetic (per-header `format!`/`to_string` + per-line formatting removed; the session-25 microbench measured 4-9× faster per op standalone).
- Confirms the session-25 diagnosis: the net regression was the pacing-churn artifact — under the K=4 server-bound load the faster user phase reads through to the net metric (st flat instead of +2µs).

### Verification

- Three new equivalence tests: `serialize_matches_reference_format` (byte-equivalence against a format!-assembled reference), `write_http_date_matches_format` (samples incl. 0 / 99999 / u32::MAX), `push_dec_padded_edges`.
- Workspace **713/713** (710 → 713); clippy zero warnings; fmt clean; smoke: both campaign binaries serve `hello.txt` identically.

### Status & next

- The serialize entry is closed (open → fixed) — **the ISSUES batch is complete**: sessions 31-36, PR #14-#18 + this branch. Remaining open ledger rows: the gzip one-off flake observation (session 32) and the B/D entry (complete except the ~1.3µs kernel-side architectural residual); external-dependency items (CI remote verification, wrk benchmarking) unchanged.

## Session 35 record (2026-12-30: h2 relay window gating — credit-limited DATA emission + park/wake on WINDOW_UPDATE; branch `fix/h2-relay-window-gating`)

> Trigger: user directive — "继续解决存在的ISSUES任务，全部完成。你自己推送提PR合并。" (resolve every remaining ISSUES ledger entry; push/PR/merge authorized per task). Batch item #5 (items #1-#4 — the flaky fd-close test hardening, client_header_timeout, proxy_intercept_errors and the master respawn — landed as sessions 31-34 / PR #14-#17).

### Implementation

- **Gated emission funnel**: `h2_append_data_frames` now reads the credit once per call (the shared mirror's `min(win_conn, win_stream)` — cf. the ngx_http_v2_filter_module `limit = min(h2c->send_window, stream->send_window)`), consumes it in ≤16384 chunks, and holds the undelivered tail in `relay_hold` when the window runs out — returning a parked flag. END_STREAM rides the last chunk only (never while bytes are held); the zero-length termination DATA needs no credit.
- **Park/wake**: an exhausted window parks the stream task (`H2Op::WindowWait`, `win_blocked` + `wake_cookie` in H2Shared); the conn task wakes it with a **NOP SQE** when the window reopens — feed_h2's WINDOW_UPDATE handling is the waiting-stream-walk equivalent (immediate, heartbeat-independent). The wake arm re-checks the credit (a stale wake re-parks) and resumes the emission; the ClientWrite completion re-parks while bytes remain held (the finish decision must not fire before END_STREAM has ridden).
- **Single-source window accounting** (the design crux — the truth lives in H2Conn, which only the conn task can reach): the relay stream gets its truth entry at dispatch/queue time (`ensure_stream_window` — stream-level WINDOW_UPDATE deltas then land instead of being dropped); the stream task decrements only the shared mirror and accumulates `relay_spent_conn/stream/sid`; the conn task absorbs the spend into the truth at the top of every feed_h2 and then overwrites the mirror from the (absorbed + WINDOW_UPDATE-updated) truth while a stream is active/parked — the single-threaded dispatch makes the absorb-then-overwrite order race-free, and the mirror is ready before the spawned/continued stream task emits.
- **Cleanup**: the stream completion clears `win_blocked`/`wake_cookie` (the spent counters ride to the next feed for absorption). Deviations recorded: HEADERS frames are not window-gated (bounded header sizes); a mid-relay INITIAL_WINDOW_SIZE change lands in the truth and reaches the mirror at the next sync.

### Verification

- **The discriminating test is the raw-frame boundary test** (`h2_proxy_window_boundary_holds_at_credit`): the client consumes nothing and never sends a WINDOW_UPDATE — the gated relay stops at exactly 65535 DATA bytes and waits in silence. **Negative control verified**: with the gating disabled the test fails (the full 200000 readable from the socket buffer) — the curl end-to-end test alone cannot prove gating (nghttp2 tolerates an over-window send).
- The curl end-to-end (`h2_proxy_large_response_respects_window`): a 200 KB proxy response over h2c arrives complete and byte-identical under nghttp2 consumption — the gating machinery does not stall or corrupt normal delivery.
- conn.rs accounting unit test (accessors, lazy entry, absorption, clamping). Boundary test green in 5 consecutive rounds; curl test 3/3.
- Workspace **710/710** (707 → 710); clippy zero warnings; fmt clean; comment-language self-checks 0.

### Status & next

- The h2 relay gating entry is closed. The batch's last item: the serialize rewrite retry (perf — the server-bound K-parallel ab protocol is available).

## Session 34 record (2026-12-30: master respawns workers unconditionally + crash-loop guard; branch `fix/master-respawn`)

> Trigger: user directive — "继续解决存在的ISSUES任务，全部完成。你自己推送提PR合并。" (resolve every remaining ISSUES ledger entry; push/PR/merge authorized per task). Batch item #4 (items #1-#3 — the flaky fd-close test hardening, client_header_timeout and proxy_intercept_errors — landed as sessions 31-33 / PR #14-#16).

### Fix

- `reap_children` respawned only clean exit(0) workers — a signal death (SIGSEGV/SIGABRT/core) or exit(1) logged "not respawning" and the service stayed down until the next HUP (nginx respawns regardless of the death cause except during shutdown). Now: **unconditional respawn regardless of the cause** (mirrors NGX_PROCESS_RESPAWN; the terminate/quit stopping phase still never respawns).
- **Crash-loop guard** (deviation — the vendor has no cap; it addresses the original concern that motivated the deviation): `RESPAWN_GUARD_WINDOW` = 1 s + `RESPAWN_GUARD_MAX` = 5 — consecutive deaths within the window of the previous one accumulate (`MasterState.rapid_deaths`/`last_death`; `respawn_allowed` is the pure policy function), a death after a healthy interval resets the count, and the cap stops respawning with an error log ("crash-loop guard: not respawning (HUP/redeploy needed)"). The respawn log now carries the raw exit status (signal deaths diagnosable).

### Verification

- 2 policy unit tests (guard sequence / reset + stopping phase) + the e2e rewrite (`respawn_clean_exit_and_crash` — QUIT respawn, **SIGKILL respawn** with the service still serving) + a new e2e (`crash_loop_guard_stops_respawn` — five rapid respawns, the sixth death trips the cap: worker count 0 + the guard log; stable in 3 consecutive rounds).
- Workspace **707/707** (704 → 707); clippy zero warnings; fmt clean; comment-language self-checks 0.

### Status & next

- The master-respawn entry is closed. The batch continues: h2 relay window gating (architectural — the biggest remaining item), then the serialize retry.

## Session 33 record (2026-12-30: proxy_intercept_errors directive — opt-in upstream-error interception on all three complete paths; branch `feat/proxy-intercept-errors`)

> Trigger: user directive — "继续解决存在的ISSUES任务，全部完成。你自己推送提PR合并。" (resolve every remaining ISSUES ledger entry; push/PR/merge authorized per task). Batch item #3 (items #1-#2 — the flaky fd-close test hardening and client_header_timeout — landed as sessions 31-32 / PR #14-#15).

### Implementation

- **Directive**: `proxy_intercept_errors` (mirrors ngx_http_proxy_module.c:410-414 — http/server/location contexts; three-level merge via `effective_proxy_intercept_errors`, default **off** — the :3943-3944 merge default; registered in the proxy module command table).
- **Decision**: `proxy_intercept_hit` (cf. ngx_http_upstream_intercept_errors :2710 — directive on + status ≥ 300 + the status contained in the resolved error_page list; the list resolves through the location inheritance chain — session 29's `effective_error_pages`). Deviation recorded: the `intercept_404` sub-flag is memcached-only (ngx_http_memcached_module.c:628) — not applicable to proxy.
- **Wiring — all three upstream-complete paths**, each mirroring the vendor's ngx_http_upstream_process_header ordering (test_next → intercept_errors → process_headers):
  - buffered `finish_proxy`: the intercept check runs before the pass-through (the session-29 default-off alignment stays the fall-through);
  - streaming start (h1): after the status-class retry decision and the health marking, before the body is relayed — `drop(sess)` + the special-response path;
  - h2 stream tasks: both the single-read `Complete` arm and the `hdr_done` streaming arm, through a new `h2_fail_wa` (the intercept-aware twin of `h2_fail` — the `!hdr_sent` special-response branch already resolves the error_page chain).
- **Intercept effect**: the upstream response is discarded; the request takes the special-response path for the upstream status (custom page / `=code` overwrite / 302 / named location — the existing `apply_error_page` machinery). A **401 intercept carries the upstream WWW-Authenticate values** (cf. the vendor's www_authenticate copy into r->headers_out) — `proxy_upstream_failed_with` / `h2_fail_wa` append them to the built-in or custom page.
- **Resolution contexts**: h1 paths resolve (server, loc) from the conn's request cycle (`request_ctx` — the same host/uri resolution as `proxy_upstream_failed`); the h2 path from the stream's request + the shared server_idx (the same as `h2_fail`).

### Verification

- 6 new tests: 4 integration (buffered 503 intercept + `=500` overwrite + custom page; streaming 503 intercept — CL > READ_BUF_CAP, the backend body never reaches the client; h2c 503 intercept via the curl harness; 401 intercept carries `WWW-Authenticate: Basic realm="demo"`) + 2 config (registration/inheritance/default off; three-level merge).
- Workspace **704/704** (698 → 704); clippy zero warnings; fmt clean; comment-language self-checks 0.
- The default-off pass-through is unchanged — `proxy_real_upstream_503_passes_through` (session 29) stays green.

### Status & next

- The proxy_intercept_errors entry is closed (open row → fixed row). The batch continues: master respawn on signal death, h2 relay window gating, serialize retry.

## Session 32 record (2026-12-30: client_header_timeout directive + request-wait deadline — per-phase 408/GOAWAY/silent-close; branch `feat/client-header-timeout`)

> Trigger: user directive — "继续解决存在的ISSUES任务，全部完成。你自己推送提PR合并。" (resolve every remaining ISSUES ledger entry; push/PR/merge authorized per task). Batch item #2 (item #1 — the flaky fd-close test hardening — landed as session 31 / PR #14).

### Implementation

- **Directive**: `client_header_timeout` (default **60s** — mirrors the ngx_http_core_module.c:3497 merge default; http/server/location contexts, three-level merge via `effective_client_header_timeout`; registered in the core module command table next to `keepalive_timeout`).
- **Deadline**: new `DeadlineKind::ClientHeader` — a fixed absolute window end on the conn (`ch_deadline`); partial data never extends it (cf. the vendor's `!rev->timer_set` re-arm guards). Arm points: accept (the first-request / TLS-handshake wait — cf. the ngx_http_init_connection :355 arm and the ngx_http_ssl_handshake :709/:786 arms), handshake completion (the post-handshake request wait — cf. ngx_http_wait_request_handler :430), a subsequent cycle's first partial read (cf. ngx_http_read_request_header :1607), and the h2 pre-first-request wait (finish_response keeps the window for those conns instead of the KaIdle ride). Clear points: request-header completion (cf. ngx_http_process_request's ngx_del_timer :2150) and the first h2 stream (cf. ngx_http_v2_create_stream deleting the conn read timer :3100-3103).
- **Fire behavior** (mirrors the vendor's per-phase timedout paths): h2 conn → GOAWAY(PROTOCOL_ERROR) then close (ngx_http_v2_read_handler :346 → finalize_connection); request bytes already received → 408 Request Timeout then close (process_request_line :1121 / process_request_header :1410 → close_request(REQUEST_TIME_OUT); error_page resolution at the http level only — the location is unknown for a partial request); no request bytes yet → silent close (wait_request_handler :383).
- **FIN discipline**: the fire path shuts the read side down first (SHUT_RD) — the armed-read io_uring file reference would otherwise swallow the FIN on a bare close (the on_keepalive_timeout discipline); SHUT_RD wakes the pending read (the stale CQE is ignored, the retention released) without touching the send side, so the 408/GOAWAY response still goes out and the close that follows completes the FIN. Found during testing — the first version closed via the sync-write path and the client never saw the EOF.
- **Plumbing**: `ch_timeout`/`ch_deadline` fields on HttpConn (the effective value taken at accept from the default server — the same criterion/deviation as ka_timeout); `register_read` re-arms the window under the fresh cookie on every read-registration cycle; the feed lifecycle clears/re-arms it (Done/Err → cleared; NeedMore → fresh when none); `H2Conn::timeout_goaway_frames` (new pub API + unit test).

### Verification

- 9 new tests: 6 integration (pre-first-request silent close; partial request line → 408 + close; partial headers → 408; keepalive second request → 408; h2 preface stall → GOAWAY code 1 + close; the body phase is not gated by the window) + 2 config (registration/invalid-value rejection; three-level inheritance + the 60s default) + 1 GOAWAY-frame unit test.
- The new test group green in 5 consecutive rounds under the full-workspace parallel build; workspace **698/698** (689 → 698); clippy zero warnings; fmt clean.
- Observation: `gzip_multi_chunk_and_206_skip` failed once during the first full-suite run (the assertion detail was not captured); it passes in 3 isolated reruns and the full rerun — recorded as a new open ledger entry (observation only, mechanism unidentified).

### Status & next

- The client_header_timeout entry is closed (open row → fixed row). Deviations recorded in the ledger: ch_timeout taken from the default server at accept (the ka_timeout criterion); no dedicated TLS-handshake-stall test (the TLS fixture is not parameterizable — the mechanism is shared with the plaintext window). The batch continues: proxy_intercept_errors, master respawn, h2 relay window gating, serialize retry.

## Session 31 record (2026-12-30: flaky fd-close verification tests hardened — peer-EOF probe replaces the bare-number assertion; branch `fix/flaky-fd-close-tests`)

> Trigger: user directive — "继续解决存在的ISSUES任务，全部完成"
> (resolve every remaining ISSUES ledger entry; push/PR/merge
> authorized per task). This session starts that batch with the
> smallest entry; the rest follow in order (client_header_timeout,
> proxy_intercept_errors, master respawn, h2 relay window gating,
> serialize retry).

### Fix

- The two 2026-12-29 fd-close tests (`proxy_session_close_fd_idempotent_no_double_close` / `proxy_session_drop_closes_fd_once`) asserted the bare fd number invalid (`fcntl` EBADF) right after `close_fd` — under the parallel suite another test can re-open the just-released number inside the check window (historically flaky: main 1-in-5 runs, the 2026-12-29 branch 2-in-7; the ledger entry deferred the fix because the check window is tiny and the pair is semantically race-proof apart from that assertion).
- Rewrote both with the session-28 race-proof pattern (established on `h2_dead_stream_never_pools_upstream_fd`): the session fd is now a socketpair end and the closure is probed through the peer — a `MSG_DONTWAIT` recv returning EOF observes the real object's state, immune to fd-number reuse (no hang on the regression path: DONTWAIT). The reuse-simulation half is kept (a test-owned `File::open` takes the released number; the second `close_fd` must not close it) — its assertion sits on the test-owned fd, race-proof by ownership.
- Production code untouched (the invariants were always correct — `close_fd` closes once and resets to -1).

### Verification

- 10 consecutive rounds of the proxy_session test group green under the full-workspace parallel build (3/3 each round); workspace **689/689** (test count unchanged — rewrite only); clippy zero warnings; `cargo fmt` clean.

### Status & next

- The flaky-test entry is closed (open row → fixed row in the ledger). The batch continues: client_header_timeout, then proxy_intercept_errors, master respawn, h2 relay window gating, serialize retry.

## Session 30 record (2026-12-30: graceful drain for idle h2 connections + heartbeat idle reaping — continuation-discipline fix + conn-read retention hardening; branch `fix/h2-idle-drain`)

> Trigger: user directive — "继续开发" (continue developing); the open
> ISSUES entry "Graceful-drain gap for idle h2 connections" selected
> (operational pain: the QUIT drain hangs on the browser's idle h2
> keepalives at every redeploy; the USR2 upgrade chain's QUIT path
> benefits as well).

### Vendor semantics (cross-checked against ngx_http_v2.c)

- The idle transition (`ngx_http_v2_handle_connection`, :623-698): no
  output queued, no stream processing → GOAWAY sent? lingering close;
  otherwise the **keepalive_timeout** timer arms (`!timer_set` guard)
  and the read handler switches to `ngx_http_v2_idle_handler` (:4582) →
  the timer fires → finalize (close).
- Init during `ngx_exiting` (:295-297): a new h2 conn finalizes at once.
- Stream creation (:3100-3103): the read timer is deleted (the header
  timeout no longer applies while a request is active).
- client_header_timeout (:306 init, :2622 header wait; default 60 s —
  ngx_http_core_module.c:3497) — **not implemented** in anginx → the
  pre-first-request stall stays out of scope (new open ledger entry).

### Fix

- `H2Shared.idle_since: Option<Instant>` — stamped when the last stream
  completes with an empty queue (cf. the keepalive arm), cleared on
  every dispatch spawn and continuation re-take.
- The heartbeat sweep (`sweep_idle_h2`, every 10 beats ≈ 1 s): reaps
  conns idle beyond `keepalive_timeout` — or immediately while draining
  (cf. ngx_exiting). The close is shutdown-first (wakes the armed read +
  sends FIN, cf. on_keepalive_timeout) → remove_task. The predicate
  (`h2_idle_for_close`): h2 conn, Reading state, no write buffer, not
  `ka_idle` (the static-path h2 conns ride the KaIdle deadline — one
  reaping mechanism per conn), the shared state idle (no busy/active/
  queued/pending/lead frames), the idle stamp elapsed (or draining).
- `close_idle_connections` (the QUIT one-shot) extended with the same
  predicate — h2 conns idle at QUIT close at once (previously: the drain
  waited indefinitely for the browser's hang-up).
- **Continuation-discipline fix** (pre-existing gap found while
  designing the sweep predicate): the `h2_stream_complete` queue pop did
  not restore `busy`/`active` — the continuation stream ran with
  busy=false → a later request bypassed the queue gate (parallel streams
  on one conn), RST aborts missed the active check, and the sweep could
  mistake a conn mid-request for idle. The pop now re-takes the right
  (`busy=true; active=sid; idle_since=None` before the spawn).
- **Conn-read retention hardening** (the session-28 pattern extended):
  `HttpConn.read_buf` Box<UnsafeCell> → Arc<[u8]>; `register_read`
  retains a clone in armed_reads; the entry is released at the real CQE
  observation (on_read / on_tls_handshake) or via the stale-CQE dispatch
  path — the teardown race class (removal while the SQE is pending → the
  kernel writing a freed buffer) is closed for the h1 idle close, the
  QUIT bulk close and the new sweep. The file-read SQEs target the
  FileSess-owned buffer (no reachable pending-removal path — unchanged).
- New `Slab::scan_cookies_if` (the non-destructive cookie scan — the
  read-only sibling of `remove_if`) + unit test.

### Verification

- New unit tests: `h2_idle_predicate_matrix` (window elapsed/not, drain
  override, pre-first-request, active stream, queued output, ka_idle
  exclusion, write buffer, non-h2) + `scan_cookies_if_collects_live_matches`.
- workspace **689/689** all pass (687 + 2); clippy zero warnings; fmt
  clean; comment-language self-check 0/0.
- The demo-server QUIT-drain verification rides the next redeploy (the
  browser's idle h2 keepalives — the original hang scenario); the
  error_page suite expectations (88 checks) verify in the same run.

### Status & next

- The ledger drain entry is closed; two new fixed rows (the continuation
  discipline, the conn-read retention); one new open entry
  (client_header_timeout not implemented).
- Remaining open items: the h2 relay window gating, the master respawn,
  the serialize retry, the flaky fd-close tests, the
  proxy_intercept_errors directive, client_header_timeout.

## Session 29 record (2026-12-30: error_page intercepts upstream-generated 5xx — inheritance-chain resolution + intercept-off pass-through alignment; branch `fix/error-page-upstream-5xx`)

> Trigger: user directive — "继续开发ISSUES里的任务" (continue
> developing the open ISSUES ledger items); the error_page upstream-5xx
> entry selected (nginx-conformance gap, vendor-verified chain).

### Diagnosis

- Root cause of the bare 504 on the demo `/slow/`: the synthesized
  failure paths guarded on the http-level list only
  (`config.error_pages`) — the demo conf sets
  `error_page 500 502 503 504 =500 /50x.html` at the **server** level
  → the list is empty → the interception silently skipped. The
  static/validate paths use `effective_error_pages(server, loc)` (the
  inheritance chain), so the 404 worked while the 504 did not; the doc
  comments of the four proxy paths claimed the inheritance the code
  did not implement.
- Second contradiction found while fixing: the buffered proxy-complete
  path (`finish_proxy`) applied error_page to **real upstream
  responses** (global list only) while the streaming path passes ≥300
  through as-is — a backend 503 was intercepted on the small body but
  passed through on the large one. nginx default
  (`proxy_intercept_errors` off — ngx_http_upstream.c:2710-2726): a
  real upstream response is never intercepted.

### Fix

- All synthesized-failure paths (`proxy_upstream_failed`, `h2_fail`,
  `chunked_body_error`, the h2 request-error closure) resolve through
  `effective_error_pages(server, loc)`; the location re-matches the
  request URI via normalize; the h2 stream tasks carry the
  listener/SNI default-server index in `H2Shared.server_idx` (the same
  carry pattern as remote_addr — stream tasks have no conn access).
- `h2_error_frames_resp` frames the synthesized response after the
  error_page resolution; `dead_status` records the overridden status
  (the LOG phase matches what the client saw).
- `finish_proxy`: no error_page for real upstream responses —
  pass-through as-is (intercept-off default; buffered and streaming
  consistent).
- The 400 parse-error / URI-normalization paths keep their documented
  http-level simplification (location unknown at that point).

### Verification

- 4 new unit tests: the server-level `error_page 504 =500 /50x.html`
  intercepting a proxy read timeout (h1 raw client + the h2c curl
  harness); the real-upstream-503 pass-through under a global
  error_page 503 (pins the removal); the server-level chunked-400
  interception.
- workspace **687/687** all pass (683 + 4); clippy zero warnings; fmt
  clean; comment-language self-check 0/0.
- Demo-suite expectations staged: `/slow/` main + TLS → 500 + custom
  page body (checks 86 → 88); conf comment / index / sub-demo /
  READMEs (EN+ZH) updated — **the server redeploy + suite run pending**
  (the demo site is under user testing).

### Status & next

- The error_page conformance gap is closed. New open ledger entry: the
  `proxy_intercept_errors` directive not implemented (the opt-in half;
  the pass-through default already matches).
- Remaining open items: the h2 relay window gating, the master
  respawn, the graceful-drain idle h2, the serialize retry, the
  flaky fd-close tests.

## Session 28 record (2026-12-30: demo-site browser-level fixes — h2 frame layer & flow control, TLS truncation, armed-read UAF, EINTR, chunked panic, TLS conf mirroring; branch `fix/h2-gzip-materialize`)

> Trigger: user directive — "https主页内的功能还是有些问题，自己控制
> 浏览器测试修复" (the HTTPS homepage still has issues; drive a
> browser to test and fix them), continuing the session-27 stream on
> the same branch; the full example/ HTTPS suite runs on the remote
> demo server per the earlier directive.

### The diagnosis chain (browser-driven, five layers deep)

1. **TLS large-body truncation** — the suite's TLS large-file checks
   exposed bodies truncated at 64 KiB boundaries. Root cause: a bulk
   `Writer::write_all` into rustls — the 64 KiB send-buffer limit
   truncates silently (`apply_limit`), `Ok(0)` on a full buffer
   surfaces as WriteZero, swallowed by `let _ =`. Fix:
   `tls_feed_and_drain` (feed → buffer full → `write_tls` drains →
   retry → final drain), applied to the HTTP/1 TLS path and the h2
   frame writer. The test-client harness (`tls_exchange`) had its own
   rustls protocol violations (feed ignoring `read_tls` consumption;
   whole-chunk feeding past the deframer limit) that masked the
   server-side truncation — fixed with the interleaved
   feed → process → drain loop. Verified: 12/12 protocol×size matrix
   sha256-exact; TLS 1 MiB now 9–15 ms; 2 unit tests (307200B, h1/h2)
   + suite sha256 checks.
2. **Worker SIGSEGV (heap corruption)** — core-dump backtrace
   (`_int_malloc ← calloc ← dispatch`) pinned an in-flight upstream
   Read SQE outliving its buffer: close does not cancel the armed
   SQE; the backend's late response (the /slow/ ~3 s sleep after a
   proxy_read_timeout teardown) copies into freed heap. Fix:
   task-owned `Arc<[u8]>` read buffers + the `armed_reads` registry
   (cookie → Arc clone; removed on a real CQE — `res != -ETIME` — or
   via the dispatch stale path; slab generations keep cookies
   unique). shutdown-first stays a best-effort wake. Verified: 3
   consecutive suite rounds, zero segfaults.
3. **EINTR-fatal run loop** — a signal interrupting `io_uring_enter`
   (strace attach) killed the worker (exit(1) → the master's
   crash-loop guard refuses to respawn). Fix: `run()`'s poll retries
   on EINTR.
4. **ka2 silent 502 (h2 pool poisoning)** — the suite's keep-alive
   reuse test failed request 1 exactly 1–2 s after each round's TLS
   /slow/ parity test. Mechanism: `h2_stream_complete` pooled the
   failed stream's upstream fd (guards vacuously true — headers never
   received); the backend's late `{"slept_ms": 3000}` landed in the
   live pooled connection; the next reuser parsed it as a corrupt
   response start → invalid-header (outside the retry classes) →
   silent 502. Fix: a dead stream closes its upstream fd before the
   pool block (nginx keepalive semantics: only cleanly completed
   exchanges are cached). Verified: 86/86 ×3, ka2 green.
5. **Browser frame-layer hangs + flow-control deadlock** — the Edge
   test (puppeteer-core over CDP, headless Edge on the host) hung on
   navigation. The CDP net-log showed TLS + ALPN h2 negotiated, the
   request sent, no response; the server logged "hpack decode
   error". A tcpdump capture on the plaintext h2c port + a curl wire
   matrix pinned two frame defects: (a) Chrome/Edge set the P flag
   (0x20) on navigation HEADERS — the 5-octet inline stream-dependency
   field went into HPACK as block-start garbage; (b) `on_priority`
   required an 8-octet payload while RFC 7540 §5.3 / nginx define 5
   (every real PRIORITY frame would have been GOAWAYed — the tests
   encoded the same wrong length). Fixes: `on_headers` strips +
   parses + folds the inline priority (cf. ngx_http_v2_state_headers
   `set_dependency`), the length check is RFC-conformant, tests
   rebuilt on 5-octet payloads. **Merge note**: PR #10
   (`fix/h2-browser-compat`) carried a frame.rs strip variant of
   the same field without the fold — deduped at the landing of both
   branches (this branch's version is the superset; the frame.rs
   strip was removed).
   After the frame fix Edge loaded the site, but the in-page 1 MiB
   fetch failed (ERR_CONNECTION_CLOSED); curl reproduced
   deterministically (stall at exactly 16384 octets on the second
   request of a reused connection, 3/3; the capture showed no client
   WINDOW_UPDATE ever arriving). Mechanism: `response_frames`
   emitted only the first MAX_FRAME chunk and parked the remainder —
   `flush_pending` runs only on client bytes, while the client (entitled
   to wait within its granted window, RFC 7540 §6.9) waits for data.
   Fix: `response_frames` flushes the pending queue immediately — the
   whole window headroom goes out (cf. ngx_http_v2_send_chain).

### Demo conf + suite

- The TLS server block lacked the main site's locations (autoindex
  /files/, SPA /probe/, regex /avatar/, error_page 5xx, proxy
  timeouts, /v1/) → every homepage feature link 404'd over HTTPS;
  the conf now mirrors them. The suite grew the TLS 1 MiB sha256
  integrity checks (h1/h2) and a /slow/ parity settle delay; the
  frameprobe block moved out (PR #10 scope).

### Verification

- workspace 672 → **679** tests, all pass (7 new: TLS large-body h1/h2,
  dead-stream-no-pool, inline-PRIORITY strip+fold, PRIORITY size
  error, reused-connection headroom, chunked saturation); fmt +
  clippy clean.
- demo suite **86/86 ×3 rounds** (ka2 green), zero segfaults, clean
  error.log; curl wire matrix (TLS + h2c × css+large / large+large /
  large×3 / large+css) all exit 0 with full sizes.
- **Edge browser test fully green**: main page 200, buttons
  (echo/stats/chunked) work, all same-origin links at their designed
  outcomes (/slow/ 504, /nope 404), bench dashboard renders, the
  1 MiB in-page fetch completes (200/1048576); only the two expected
  console errors remain.

### nginx conformance audit (post-fix review)

- Audited every branch change against the vendor 1.27.4 source:
  the `on_headers` P-flag handling mirrors ngx_http_v2_state_headers
  (length / empty-block SIZE_ERROR paths, self-dependency PROTOCOL_ERROR,
  dependency/exclusive/weight parsing, the set_dependency fold; the
  priority budget stays PRIORITY-frame-only — inline priority does not
  consume it, same as the vendor); the PRIORITY 5-octet payload matches
  NGX_HTTP_V2_PRIORITY_SIZE; the response_frames headroom flush matches
  the output-filter gating (ngx_http_v2_filter_module.c — limit = min
  (connection, stream) window, frame-size chunking, WINDOW_UPDATE resume
  via the waiting-stream walk; MAX_FRAME 16384 is always legal — RFC
  7540 §6.5.2 mandates MAX_FRAME_SIZE ≥ 16384); the dead-stream close
  (never pooled) matches the keepalive module (only cleanly completed
  exchanges are cached); the EINTR retry, the tls feed-and-drain
  (complete-delivery semantics), the ALPN dual protocol and the
  materialize gzip all mirror their nginx counterparts.
- **One misalignment found and fixed**: the chunked size-line saturation
  folded into wait-for-more (Truncated → Continue) where nginx rejects
  an over-bound size line immediately (ngx_http_parse.c sw_chunk_size:
  `size > NGX_MAX_OFF_T_VALUE / 16 → invalid` → 400). Fix: the
  accumulation cap rejects it (InvalidSize → immediate 400), the
  data-availability guard stays in the wrap-independent form, and a
  within-bound declared size remains wait-for-more (the nginx AGAIN
  length accounting). Test updated (900×'A' → InvalidSize; a 2^52−1
  declaration → Truncated).
- **One pre-existing gap found (open ledger row)**: the h2 proxy relay
  path (stream task) chunks DATA at 16384 but never gates on the send
  windows (nginx gates every output through the filter module) — a large
  h2 proxy response can overrun the client's window. Not introduced by
  this branch; every demo proxy endpoint is small, so the suite never
  exercises it.

### Ledger

- 9 fixed rows + 2 open observations added (error_page upstream-5xx
  pass-through — vendor-verified deviation; master no-respawn on
  signal death — deliberate deviation); the fd-reuse-race open row
  gained the session-28 corroboration (the new pool test hit the
  race under parallel load and was hardened with the socketpair-peer
  EOF probe pattern).

## Session 27 record, part 2 (2026-12-30: demo-site HTTPS — h2 + gzip materialization, TLS ALPN dual-protocol, demo-suite expansion; branch `fix/h2-gzip-materialize`)

> Trigger: user report — after the frame-layer fix (part 1, branch
> `fix/h2-browser-compat` / PR #10) the browser no longer spins but
> renders a **blank page**; follow-up directive: run all example/
> HTTPS feature tests on the demo server and fix what they expose
> (same branch). Branch: `fix/h2-gzip-materialize` (from the latest
> main per the start-point discipline).

### Diagnosis

- The access log showed the browser's h2 requests completing (200,
  3730 body bytes) — the document was delivered; the rendering
  failed client-side.
- A curl h2 fetch **with** `Accept-Encoding: gzip` exposed the
  mismatch: the response announced `Content-Encoding: gzip` +
  `Vary: Accept-Encoding` but the body was the **raw** 3730B HTML
  (`file`: plain text). The HTTP/1.1 path with the same header
  returned genuine gzip (1858B, `1f 8b` magic). Browsers always send
  Accept-Encoding — bare curl and the raw-socket probes never did,
  which is why the suite (and every earlier probe) missed it.
- Mechanism: the postprocess gzip branch announces the encoding on
  the streaming file response (chunked + Content-Encoding + Vary)
  and defers compression to the HTTP/1 file-read-loop encoder
  (`gzip_level` on `StreamedFile`); the h2 path then materializes
  the file into the full body (`static_mod::materialize`) and sends
  it as-is — raw bytes under the gzip announcement (`response_frames`
  strips the chunked framing, correctly for h2).

### Fix (landed)

- `static_mod::materialize` compresses the body when `gzip_level` is
  set (`crate::gzip::compress`; the practically unreachable
  compression-error path keeps the raw body and drops the encoding
  claims so the response stays consistent). No-flag responses are
  untouched (the synchronous `serve()` fallback and the sub_filter
  path run before the gzip branch — `gzip_level` is None there).

### TLS ALPN dual-protocol + demo-suite HTTPS expansion (landed)

- Per the follow-up directive (run all example/ HTTPS feature tests
  on the demo server; fix what they expose), the suite was
  expanded **70 → 81 tests** and one more deviation fixed:
  - Section F additions (browser-scenario regressions): TLS-h2 +
    `Accept-Encoding: gzip` (compressed roundtrip via
    `--compressed` + genuine-compression magic bytes + the
    Content-Encoding/Vary announcements — the blank-page layer),
    browser-style rich request headers, and raw-socket probes for
    the PRIORITY-flag HEADERS and split-frame cases (the spinner
    layer; frame-level regressions also live in the part-1 unit
    tests). Two test-harness bugs found and fixed while adding
    them: `gethdrs` lacked `-k` (the demo cert is not in the
    server trust store → empty header dumps) and the Vary
    assertion expected a lowercased value (h2 lowercases field
    names, not values).
  - **TLS ALPN dual-protocol**: the server ALPN list was h2-only —
    an http/1.1-only client was rejected at the handshake; nginx
    serves h2 + http/1.1. Fixed: the list gains http/1.1. The
    TLS→HTTP/1 dispatch path (previously never exercised — ALPN
    always selected h2) verified live on the server: static 200,
    proxy echo, gzip body (1f8b), browser path unchanged (h2 still
    selected for h2 offers), ALPN selection confirmed both ways
    (openssl probes). New unit test `tls_alpn_http11_only_get`;
    suite additions: TLS http/1.1 static / proxy / gzip. Closes
    the ALPN deviation entry logged on `fix/h2-browser-compat`
    (PR #10) — that open row is dropped at merge.

### Verification

- Workspace **672/672** (3 new unit tests: materialize gzip flag →
  magic + decompress roundtrip; no flag → raw body; TLS ALPN
  http/1.1-only get); clippy zero warnings; fmt clean.
- Demo server suite: **81/81** — the 70-test baseline plus
  the 11 new HTTPS tests, all passing on the deployed binary.
- Demo server redeploy (incremental build + restart): h2 +
  accept-encoding → 1858B gzip body, gunzip == the original 3730B
  page; h2 without accept-encoding → raw 3730B; HTTP/1.1 unchanged;
  the part-1 probe matrix re-run on the combined binary: 5/5 at 200,
  error.log clean.
- Browser re-check: user-side retry pending.

### Status & next

- Open (logged): the graceful-drain gap for idle h2 connections
  (`close_idle_connections` excludes them; QUIT hangs on the
  browser's idle h2 keepalive during redeploys — TERM fallback used);
  the nginx-semantics cross-check is noted in the entry. The ALPN
  deviation is closed by this branch (fixed row — the open row was
  dropped from PR #10 at the merge).
- Merge note: parts 1 and 2 touched the same ledger/progress areas
  — resolved at the landing of both branches (PR #11 first, then
  PR #10): the frame.rs strip was deduped in favor of the
  session-28 conn.rs fold; both records stand.

## Session 27 record (2026-12-30: h2 browser-compat — the deployed-demo-site spinner root-caused and fixed: inline PRIORITY field, cross-read frame reassembly, GOAWAY on protocol errors)

> Trigger: user report — the browser spins forever on the deployed
> demo site (its TLS endpoint :18443). Branch:
> `fix/h2-browser-compat` (created from the latest main per the
> start-point discipline).

### Diagnosis (live-server evidence)

- error.log correlation: six "hpack decode error" warnings timed
  exactly with the user's browser attempts; zero access-log entries
  → every browser request died before completion. curl over h2
  succeeded throughout (nghttp2 never sets the HEADERS PRIORITY
  flag; Chrome/Blink does).
- Raw-socket probe matrix against the running server (python3,
  ALPN h2): normal single-write → 200; HEADERS with the PRIORITY
  flag (dep 0 / weight 201 and 16) → "hpack decode error", only the
  SETTINGS pair returned, **connection left hanging** (the
  spinner); a HEADERS frame split mid-frame across two writes →
  GOAWAY ("frame error"); writes split at frame boundaries → 200.
- Mechanism: (1) `parse_frame` stripped PADDING but not the
  PRIORITY flag's 5-octet inline field → HPACK consumed priority
  bytes as representation forms; (2) `H2Conn::feed` dropped the
  unconsumed tail of an incomplete frame → any frame spanning read
  boundaries desynchronized the connection; (3) the hpack /
  pseudo-header / method / path / DATA-ordering error paths emitted
  a bare `ProtocolError` event with no GOAWAY and no close → the
  client waited forever (the spinner amplifier — confirmed live
  during the redeploy: the user's spinning tab held an ESTAB
  connection that blocked the worker's graceful drain, QUIT hung
  until TERM).
- Also probed: TLS ALPN offers h2 only — an http/1.1-only client is
  rejected at the handshake (nginx offers h2 + http/1.1). Logged as
  an open deviation (not fixed here — scope: ALPN list + the TLS
  http/1.1 dispatch verification).

### Fix (landed)

- `frame.rs`: `parse_frame` strips the inline priority field for
  HEADERS after the padding strip ([pad_len][priority][fragment]
  [padding]; <5 octets → frame error; other frame types untouched).
- `conn.rs`: `H2Conn::pending` leftover buffer — `feed` prepends the
  previous feed's unconsumed tail and retains any new incomplete
  tail (bounded by the 65535 frame-length cap); `maybe_complete`
  takes the frame out-buffer; every connection-level protocol error
  (hpack decode, unknown pseudo-header, missing/invalid :method,
  missing :path, DATA before END_HEADERS) now emits GOAWAY and
  closes (cf. ngx_http_v2_connection_error).

### Verification

- Workspace **676/676** (7 new regressions: 4 frame-level + 3
  connection-level; the DATA-before-END_HEADERS assertion
  extended); clippy zero warnings; fmt clean.
- Redeploy on the demo server (incremental build + restart): the
  full probe matrix returns **200 on all five cases** (PRIORITY
  flag ×2, split frame, boundary split, normal) with **zero new
  error.log entries**; curl h2 + HTTP/1.1 health checks pass.
- Browser re-check: user-side retry pending (the spinner report
  comes from the user's browser).

### Status & next

- The browser h2 path is fixed at the frame layer; the HTTP/1.1
  plaintext port (18080) was unaffected throughout.
- Open: the serialize-side retry remains the only queued perf item
  (the TLS ALPN h2-only deviation noted above was closed by the
  part-2 ALPN fix at the merge).

> Merge note (2026-12-30): landed together with
> `fix/h2-gzip-materialize` (PR #11 merged first) — the frame.rs
> inline-field strip was removed in favor of the session-28
> `on_headers` parse + fold + validate (the superset, cf.
> ngx_http_v2_state_headers); the cross-read frame reassembly and
> the protocol-error GOAWAY land as-is.

## Session 26 record (2026-12-29: B/D special — parser/lookup constants + proxy per-request machinery landed; the server-bound measurement protocol closes the pacing-churn question)

> Trigger: user directive — finish the remaining B/D targets, then
> merge the branch commits and push. Branch:
> `perf/bd-hotpath-microopt` (continued).

### Targets 3+4 — the zero-allocation hot-path bundle (LANDED)

Survey first: the per-request allocation inventory — ~19–20
malloc/free pairs on the B path (parser rebuild at the keepalive
transition, per-header name/value clones, the path/host strings, two
`remote_addr` formats, the `decide_keep_alive` lowercase copy, the
`find_server_for` lowercase + refs Vec, the effective root/index
clones) and ~30 on the D path (the same plus the whole-request clone
in `start_proxy`). Changes (all behavior-preserving):

- **Parser buffer reuse**: `RequestParser::reset()` (+ the
  `RequestLineParser`/`HeadersParser` sub-reset) — the keepalive
  transition rebuilds the pipeline state like a fresh parser but
  keeps the internal buffer capacity (~6–7 allocations per request
  avoided; the `ngx_http_set_keepalive` rebuild semantics are
  unchanged — `is_idle` and the parse state reset identically; a
  regression test covers partial/completed/args cycles).
- **Zero-copy UTF-8 views**: the `utf8_view` helper (valid input
  borrows the parsed bytes; malformed input falls back to the lossy
  conversion — same product as before) replaces the
  `from_utf8_lossy().into_owned()` copies for the path/host strings
  in the header-phase derivation and `postprocess_response` (~4
  allocations).
- **Per-connection peer-address cache**: `HttpConn::peer_str`
  (formatted once at accept) feeds `PhaseCtx.remote_addr` and the
  LOG phase instead of two per-request `to_string()` calls; the h2
  shared state takes it from the cache.
- **Zero-allocation case-insensitive scans**: `ci_contains` replaces
  the lowercase-then-contains pattern in `decide_keep_alive` and the
  three upstream-close checks; `find_server_for` /
  `match_wildcard_names` rewritten as a single-pass ASCII
  case-insensitive direct comparison (no `to_lowercase`, no
  `format!`, no refs Vec — mirroring the ngx_strlow A-Z range; the
  regex branch keeps its lowercase copy as the cold path).
- **Borrowed PhaseCtx config**: `effective_root` / `effective_index`
  return references (unified-lifetime, cf. `effective_proxy_pass`);
  `PhaseCtx.root/index` borrowed (~3 allocations).
- **Proxy per-request machinery (D)**: `start_proxy` no longer clones
  the whole `ParsedRequest` — the method is extracted up front and
  the borrows are scoped to the hash-key and request-build sites
  (~10 deep allocations avoided); the streaming finalize moves the
  header list into the synthesized log response instead of cloning
  it (keep_alive pre-copied); `build_proxy_request` writes the Host
  header directly into the output buffer (no `format!` temp).

### Measurement — the server-bound protocol closes the churn question

The session-25 single-instance ab harness first showed the bundle at
**ut −13.8% but net +6.6% (st +24.4%)** — the exact pacing-churn
signature of the reverted serialize rewrite (the faster user phase
makes workers reach their io_uring wait earlier under ab's pacing →
more block/wake cycles → scheduler/wake kernel time). Telling detail:
the four low-churn windows of that run (pairs 8/11/12/14) had the new
total clearly below base (9.3–10.5 vs 10.5–12µs).

**Server-bound variant** (K parallel ab instances saturating the
server — the retry condition recorded in the ISSUES serialize entry,
approximated on this VM with no new tooling):

- B class (K=4, 12 pairs, 400k reqs): ut −13.44% / st +0.59% /
  **total −5.81%** (11.400 → 10.738µs/req; the new total lower in
  12/12 pairs, ut lower in 12/12 — zero overlap).
- D class (K=2 — the vendor-nginx upstream stays off the critical
  path, 12 pairs, 400k reqs): ut −13.31% / st +1.24% / **total
  −2.64%** (32.175 → 31.325µs/req; the new total lower in 11/12, ut
  lower in 12/12).
- The ut win matches the allocation arithmetic (~19–20 allocs ≈
  0.66µs on B; D adds the request-clone removal ≈ 1.19µs) — the
  mechanism is confirmed and the st penalty is fully accounted for
  by the pacing artifact (st flat under server-bound load).

### Verification

- Workspace **665/665** (the parser reset test added); demo site
  **70/70**; clippy --all-targets zero warnings; fmt clean.
- Smoke before measurement: both binaries serve B (200 hello world)
  and D (200 via the vendor-nginx upstream on :8081).

### Status & next

- B/D special: targets 1 (syscalls), 3 (construction side) and 4
  (parser/lookup + proxy machinery) landed; the serialize-side retry
  is the only queued item (open ISSUES entry — the protocol is now
  available). The ~1.3µs kernel-side residual (io_uring structure vs
  epoll) is architectural — not a micro-optimization target.
- Measurement caveat superseded: on this VM the CPU/req metric is
  reliable **under server-bound load** (parallel ab); single-instance
  ab pacing systematically penalizes the faster subject via st churn
  — record the load mode with every result.
- Branch hygiene: the four session-25/26 commits squashed into one
  `perf:` commit per the commit-hygiene rule; pushed
  (user-authorized).

## Session 25 record (2026-12-29: B/D micro-optimization special — syscall consolidation landed; serialize rewrite investigated and reverted)

> Trigger: user directive — after the ledger fixes were pushed and
> PR'd (PR #7, the timeout-SQE session), open the B/D
> micro-optimization special. Branch: `perf/bd-hotpath-microopt`
> (from main `7c895a8`).

### Measurement infrastructure (throwaway, VM /tmp — not in the repo)

- **Interleaved A/B harness**: pair-alternating binaries (order
  hedged), per-run metrics = RPS + **CPU/req** (worker utime+stime
  delta from /proc over the ab measurement window / complete
  requests); B-class load `-k -n 400000 -c 50`. Extended during the
  session: utime/stime split, minflt counters, master-process
  exclusion.
- **Noise floor** (self-vs-self, 12 pairs): median swing ±3.6%,
  per-sample σ ≈ 1µs. **RPS is unusable on this VM** (guest clock
  jumps: outliers up to 1.47M RPS) — CPU/req is the metric of record.
- **Same-VM nginx reference**: 7.78µs/req (B-class, samples
  7.67/9.15/7.78) vs the anginx main baseline ~13.8µs (+77% —
  consistent with the session-22 WSL2 finding of 12.6 vs 7.5).

### Change #1 — syscall consolidation (LANDED, commit `23ef381`)

- `serve_path`: the triple probe (is_dir + is_file + metadata — three
  stats) consolidated into one `std::fs::metadata` (type/size/mtime
  from the single probe; a failing probe folds into the 404 arm —
  semantics equivalent to the former triple; the index-candidate cold
  path re-probes the resolved file).
- `read_range`: lseek+read → `FileExt::read_at` (pread; the short-read
  loop preserves the read_exact semantics incl. the UnexpectedEof
  message).
- File syscalls per request: **6 → 3** (stat/open/pread; nginx's
  open+fstat is 2).
- Measured: B-class CPU/req median **14.1 → 11.78µs (−16.5%, 6/6
  pairs)**; re-confirmed across later runs (10.0–11.8µs).
- Verified: ngx-http 378/378, workspace **664/664**; clippy
  --all-targets zero warnings; fmt clean.

### Change #2 attempt — allocation-free serialize (INVESTIGATED, REVERTED → ISSUES open entry)

- The rewrite: per-line `format!` → direct byte writes + buffer-writing
  `write_http_date` + compile-time `SERVER_STR` constant.
- Microbench (standalone; with and without per-iteration allocation
  churn): new 73–160ns vs old 674–688ns per op — **4–9× faster**.
- Server level: utime/req −1.3µs (win confirmed, matches the
  microbench) **but stime/req +1.9–2.3µs → net CPU/req regressed
  +5.6–22% across 6 independent runs (46 pairs; every run favored the
  old serialize)**.
- Diagnostics (all ruled out as the cause): syscall inventory
  identical (strace -c -f over 200k requests: totals 1,016,472 vs
  1,016,461; per-request write/openat/statx/pread64/close identical;
  io_uring_enter 16090 vs 16075); page faults zero both sides
  (minflt/req 0.000); master-process exclusion — no change; the huge
  wait4 count in the strace summary identified as a tracer artifact
  (targeted trace: 14 real calls); codegen clean (no hardware
  divisions — umulh magic multiplications; serialize ~3KB in both
  binaries; sizes equal within 56B).
- **Reverted** (tree = change-#1 state); the design + all measurement
  data are recorded in the ISSUES open entry for a retry with better
  tooling (perf / context-switch counters on a PMU-capable machine,
  or the WSL2 x86_64 host where the session-22 protocol runs).
- Bug caught during the attempt: the first `push_dec_padded` had an
  unbounded padding loop (`while buf.len() - i < width` — neither
  operand changes) → infinite Vec growth → **OOM SIGKILL** during test
  runs (deterministic, with free memory — initially misread as
  transient). Diagnosed by standalone bisection (minimal-repro
  variants) in minutes; fixed to a counted `for _ in digits..width`
  before the measurement campaign (the reverted design carried the
  fix). Lesson: "deterministic SIGKILL with free memory" = unbounded
  allocation.
- **Perf follow-up (mechanism candidate)**: software-event comparison
  under the identical load (perf stat attached to the server pids, 3
  samples per side; tools installed via apt): **context-switches
  opt2b ≈ 2.5–3× opt1** (medians ~28k vs ~10k per 400k-request run;
  3/3 directional agreement), page-faults and cpu-migrations flat.
  Candidate mechanism: the faster user phase makes the worker reach
  its io_uring wait earlier — under the ab-paced load (single-threaded
  ab caps at ~230–260k RPS on this VM) the next CQE is not yet ready,
  so the worker blocks/wakes more often; the extra scheduler/wake
  cycles account for part — not all, quantitatively (~+0.1–0.4µs/req
  converted vs the observed +2µs stime) — of the stime rise.
  Implication: **an ab-paced platform systematically penalizes a
  faster subject via pacing churn** — a server-bound load generator is
  required to re-adjudicate the rewrite fairly; the utime win stands
  independently. The ISSUES entry was upgraded from "mechanism
  unidentified" accordingly.

### Change #3 — construction-side allocation cleanup (LANDED, commit `35ea9e7`)

- Hot-path `StreamedFile.path` move-not-clone (`serve_path`);
  `finalize_response` take-not-clone (`resp.file`); `HttpResponse::new`
  headers pre-sized (capacity 8 — a typical static/proxy response
  pushes 4–8 headers; the 1→2→4→8 growth reallocs are pure overhead).
- Measured (interleaved A/B, 12 pairs): cpu/req median 10.97 →
  10.89µs (−0.2µs mean, 7/12 pairs negative) — the expected effect
  (~200ns) sits **below the harness noise floor** (self-comparison
  ±3.6%); **no regression signal, no stime anomaly recurrence**. Kept
  on mechanism (strictly fewer allocations per file response) +
  no-regression measurement. Verified: ngx-http 378/378 (behavior
  unchanged — pure allocation-path cleanup).

### Status & next

- Branch state: `23ef381` (change #1) + `9d32687` (docs) + `35ea9e7`
  (change #3) + this record's updates.
- **Same-VM nginx ut/st split** (measured this session, 3 samples):
  nginx ut ~2.55 / st ~4.83 / total 7.38µs vs the anginx change-#1
  state ut ~5.2 / st ~6.2 / total ~11.4µs — the residual gap splits
  ~2.6µs user-side + ~1.3µs kernel-side (io_uring structure vs
  epoll).
- Remaining identified targets (ISSUES B/D entry): parser/lookup
  constants (the largest identifiable user-side chunk once the
  blocked serialize fat ~500ns is set aside); proxy per-request
  machinery (D's residual). The construction side is done (change
  #3); the serialize side stays blocked by the pacing-churn entry.
- Measurement caveat learned this session: CPU/req deltas below ~5%
  are not resolvable on this ab-paced VM (pacing churn penalizes the
  faster subject; noise floor ±3.6%) — sub-noise items are kept on
  mechanism + regression-guard only.
- Note: the session-22 baseline ratios were measured on a different
  machine (WSL2 16 vCPU pinned) — not comparable to this VM;
  per-change acceptance here = the interleaved A/B CPU/req protocol
  (this session's harness).

## Session 24 record (2026-12-29: issue-ledger items — heartbeat-driven deadline tracking)

> Trigger: user directive — solve the ISSUES-ledger items first.
> Branch: `perf/timeout-sqe-heartbeat` (from main at `7c895a8`). Two
> of the three open ledger items landed in this session; the third
> (B/D hot-path gap) stays queued as the dedicated micro-optimization
> session.

### Ledger item — timeout-SQE accumulation (open → fixed)

- **Change**: the per-arm one-shot `Timeout` SQEs (keepalive idle
  re-arm + proxy connect/send/read phases + h2 stream phases) are
  replaced by the heartbeat-driven `DeadlineTable` (HashMap
  cookie → (Instant, kind)): armed at every operation registration
  (re-arm replaces — cf. ngx_add_timer), purged at task removal via
  the new `remove_task` wrapper covering all 15 `slab.remove` sites
  (cf. ngx_del_timer), swept on the bulk idle-close path
  (`close_idle_connections`), and fired by the existing 100ms
  heartbeat with state/kind validation against the live task
  (`fire_deadline` injects a synthetic ETIME into the unchanged
  handlers — the 504/retry paths are identical).
- **Removed**: `KA_TIMEOUT_BIT` + its dispatch branch,
  `HttpConn::ka_ts`, `ProxySession::timeout_ts` (UnsafeCell + 5 init
  sites), `push_proxy_timeout` / `push_h2_timeout` (the unsafe
  raw-pointer SQE arms) — the timeout machinery is now bounded by
  *live* tasks instead of accumulating per-request kernel timer
  objects (request rate × timeout window).
- **Deviation**: dispatch latency ≤ heartbeat period (100ms) — same
  class as the DNS-polling / stop-signal paths; immaterial for
  second-granularity timeout directives (noted in code +
  burst-handling.md).
- **Verification**: 4 new `DeadlineTable` unit tests (arm/expire,
  re-arm replacement, purge, sweep); workspace 664 → 668 all pass;
  clippy --all-targets zero warnings; fmt clean; demo suite 70/70
  incl. the `keepalive_timeout 2s` idle-close (real-config timeout
  path).
- **Bench regression check**: the session-22 baseline ratios
  (A 102.2 / B 89.9 / …) were measured on a different machine (WSL2,
  16 vCPU, pinned, ROUNDS=5 medians — per the m9-report environment
  table) and are **not comparable** to this 4-CPU colima VM (pinning
  auto-skipped at <8 CPUs). Same-machine sanity: two 1-round
  bench-m9 runs (main vs branch binary) were noise-dominated (the
  nginx-side controls swung up to 2.3× between runs); a focused
  interleaved A/B on the B scenario (the most-affected path — the
  keepalive arm runs per request) gave main median 230.0k RPS vs
  branch 270.2k (**117.5%** — no regression; both sides swung
  204k–274k, the VM's noise floor). The burst-handling P1 acceptance
  items (B-class 70k-RPS RSS stability, full bench-m9 regression)
  ride the queued B/D micro-optimization session's A/B protocol.

### Ledger item — stale `listener.rs` comment (open → fixed)

- Folded into this branch per the ledger's deferral note ("fold into
  the next code-touching commit"): the module header now documents
  `SO_REUSEPORT` via `Listener::bind_reuseport` (applied by
  `master::init_listeners`, tested at listener.rs:302). No behavior
  change.

### New ledger entry — flaky `close_fd` unit tests (open)

- `proxy_session_close_fd_idempotent_no_double_close` /
  `proxy_session_drop_closes_fd_once` assert a bare fd number is
  invalid right after `close_fd` — parallel test threads can re-open
  the released number inside the check window (observed:
  `fcntl(fd, F_GETFD)` returning 1 for a re-opened FD_CLOEXEC
  socket). A/B stash measurement confirmed pre-existing: main
  1-fail/5-runs vs branch 2-fail/7-runs — unrelated to this change;
  production code unaffected (`close_fd` closes once and resets to
  -1; the race-proof idempotency half passes). Test-only hardening
  deferred (candidates logged in ISSUES).

### Docs

- ISSUES.md / .zh.md: the two entries moved to Fixed; the flaky-test
  entry opened (open count 3 → 2).
- burst-handling.md / .zh.md: P1 marked LANDED (with an
  implementation-shape note — table instead of fields, same
  semantics); the P3 listener-comment item marked done; queue status
  updated (P1 landed ahead of P0 per the user's ledger-first
  direction).
- PROGRESS.md / .zh.md: this record + next-steps + test baseline
  668.
- CLAUDE.md: quick-reference test count refreshed (480 → 668).

## Session 23 record (2026-12-29: io_uring burst-semantics verification + burst-handling plan drafted)

> Trigger: user question — "io_uring requires fixed SQ/CQ depth — what
> happens under a sudden burst? How does nginx handle it? Does nginx
> have this problem?" — followed by a fact-check analysis of an
> external reference note. **Docs-only session** (no code changes;
> workspace stays at 664 tests). Branch:
> `perf/bench-repro-static-fastpath`.

### Verified findings (vendor nginx 1.27.4 + local kernel uapi headers)

- **nginx has zero io_uring**: grep hits across all of `src/` are
  zero; event modules are epoll/kqueue/poll/devpoll/eventport/select/
  iocp/win32. The reference note's "nginx 1.21+ experimental io_uring"
  and its entire "nginx SQE-starvation" narrative are fabricated; web
  search returned nothing usable, conclusions rest on vendor source.
- nginx's only fixed-depth I/O queue = the **libaio** context
  (`io_setup(worker_aio_requests)`, default 32 —
  `ngx_epoll_module.c:168-172`/`:278`); full-queue degrades that
  request to a synchronous read (`ngx_linux_aio_read.c:121-123`:
  EAGAIN → `ngx_read_file`).
- io_uring semantics corrected: SQ slot release is tied to
  **submission**, not completion reaping (the note's "wait for CQE
  before resubmitting" would serialize the pipeline); CQ overflow →
  kernel overflow list + `IORING_SQ_CQ_OVERFLOW` flag (uapi
  `io_uring.h:460`), no `-EBUSY` path.
- anginx ring invariant confirmed: SQ 2048 / CQ 4096 (`IoUring::new`
  default 2×); single-pass submission burst ≤ 2048 < CQ → CQ overflow
  structurally excluded; `poll(1)` reaps all CQEs per wake
  (`http_server.rs:1797-1808`).
- reuseport status clarified: the directive is landed
  (`Listener::bind_reuseport`, applied by `init_listeners`; test
  `listener.rs:302`), but workers share the master's fd — per-worker
  cloning is a documented deviation (user-guide); the `listener.rs:6-7`
  module comment is stale ("left for later") → new ISSUES open entry.

### Plan drafted — `docs/burst-handling.md` (+ `.zh.md`)

Five design principles + verified current-state table + prioritized
items: **P0** unified push-failure policy (two assert sites
`http_server.rs:1885`/`:3681` + 16 unchecked bare `ring.push` sites →
clean worker exit + master respawn; panic = non-clean exit = no
respawn = permanent capacity loss), **P1** timeout-SQE elimination via
heartbeat deadlines (= ISSUES open entry #1's deferred scope; the
100ms MULTISHOT heartbeat infrastructure already exists,
`http_server.rs:114`/`:1891-1897`), **P2** reuseport per-worker accept
spreading (optional — revisits the documented shared-fd deviation;
current model verified at c=1000), **P3** defensive/parity items.
Explicit non-goals (4) + verification plan (c=1000 re-run, c=2000
burst vs worker_connections, fault injection, B-class RSS stability,
bench-m9 regression) recorded.

**Implementation deferred per user decision** (2026-12-29): plan
documented first, development starts later on a new branch after
confirmation. Branch pushed to remote at user request (session-22
commits `40bfe68`/`ea8da4f`/`0ab9c36` + this doc commit).

## Session 22 record (2026-12-29: performance special — reproducibility infrastructure + handler-context IO optimizations)

> Trigger: user-directed performance special — compare/analyze vs
> nginx, benchmark, target ≥99% of nginx throughput (ideally exceed),
> resource-limited stress environment with stable cross-machine
> reproduction. Branch: `perf/bench-repro-static-fastpath`.

### Environment & methodology (bench-m9.sh rebuild)

- Host: WSL2 (Linux 6.18.58.1-microsoft-standard-WSL2), 16 vCPU
  (Ryzen 7 9800X3D), 24 GB. nginx 1.27.4 rebuilt with
  `--with-http_sub_module --without-http_rewrite_module` (no PCRE dev
  files on host; bench configs use no rewrite/regex). ab: official
  apache2-utils debs extracted root-less (`AB=` override +
  `LD_LIBRARY_PATH`; wrk/wrk2 remain policy-blocked).
- Reproducibility infrastructure: CPU pinning (taskset; server 0-3 /
  origin 4-7 / ab 8-11, auto-plan by CPU count), fixed
  worker_processes 4 both sides, substantial per-scenario warmup at
  measured concurrency, run lengths ≥ ~3s per side (sub-second runs
  measured ±8pp transient swings), multi-round median + odd/even
  order hedging + 1s inter-scenario cooldown, CV% drift metric,
  sanity filter (WSL2 clock-jump negative metrics → bounded retry),
  env snapshot → `results/env.txt`.
- WSL2 quirks encountered: guest clock resync corrupting ab rounds
  (sanity filter); no perf/strace available (no sudo) → code-reading
  + controlled-experiment analysis instead of profiling.

### Wave-model analysis & optimizations

Structural finding: anginx serialized multiple io_uring waves per
request (static: header write → file read → body write = 3; proxy:
client-read → connect → send → response-read = 4) while nginx
completes IO in the handler context (1 epoll wait + synchronous IO).
Per-wave cost is significant on WSL2. Four optimizations landed, each
with the full verification battery (workspace tests, clippy, fmt,
comment-language greps):

1. **Synchronous file fast path** (`SYNC_FILE_MAX` 64 KiB,
   `finalize_response`): small streamed bodies read inline
   (`read_range`; failure → 404 + LOG re-run) → single write pass.
   B: 3 waves → 1.
2. **Synchronous write fast path** (`SYNC_WRITE_MAX` 64 KiB, non-TLS,
   `commit_write`): direct non-blocking `write(2)` loop; full accept →
   inline `write_complete` (extracted from `on_write`, shared with the
   async CQE path); EAGAIN/hard-error/TLS/pipeline-depth>16 → async
   fallback (depth bound: pipelined re-feed nests synchronously).
3. **Streaming chunk enlargement** (`FILE_READ_CAP` 256 KiB): FileSess
   owns a dedicated chunk buffer (client-header buffer unchanged at
   8192); 1 MiB body ~256 → ~8-9 waves.
4. **Synchronous upstream request write** (`proxy_send_request`):
   small request buffers written inline to the connected upstream
   socket; full accept → response read armed directly; connect-complete
   and pool-reuse paths both covered. D: 4 → 3 waves. (Inline
   `connect()` evaluated and rejected: loopback non-blocking connect
   EINPROGRESS 500/500 on this kernel.)

Tests: 2 new regression tests (sync-path boundary 64KiB/64KiB+1,
small-file Range offset); workspace 661 → 663.

### Results (ROUNDS=5 verification run; details in the benchmark report session-22 section)

| Scenario | Ratio | Session-start baseline |
|---|---:|---:|
| A static small no keep-alive | **102.2%** | 91.1% |
| B static small keep-alive | **89.9%** | 65.4% |
| C static large 1MB | **101.3%** | 88.2% |
| D proxied small keep-alive | **94.0%** | 96.8% (1-round, noisy) |
| E concat (tested side only) | 15.0k RPS | — |
| F sub_filter | **99.1%** | 80.9% |
| G static large sendfile | **98.2%** | 97.0% |

Supplementary: B standalone alternating ×5 → 89.6% median (real, not
a bench artifact); per-request CPU at B load: nginx 7.5µs vs ours
12.6µs (+68%, neither side saturated — burst-queue amplification);
-c 1 B latency parity (0.267 vs 0.269ms); ab ~10% of one core (not
the limiter).

### Assessment

Four of six scenarios at/above the ≥99% line (A/C exceed; F/G at the
line within host noise). B (~90%) and D (~94%) below — root-caused to
per-request CPU overhead with identified targets (syscall
consolidation, allocation-free header serialization, parser
constants, proxy machinery); logged as open issues (including the
discovered timeout-SQE accumulation — per-request `Timeout` SQEs never
cancelled, pending kernel timers grow with rate × window) and queued
as the priority follow-up session.

### Visual benchmark component (`example/bench`)

Added on the same branch at user request: a self-contained benchmark
dashboard — browser-side parameter tuning (scenario / `-c` / `-n` /
rounds / warmup / pinning), a live progress panel, progressively
rendered canvas charts (grouped RPS + latency bars, ratio chips
against the 99% target, hover tooltips, detail table with per-round
samples), results persisted to `run/results.json`. Architecture
follows the demo-backend pattern: Python-stdlib control plane
(`serve.py`, 127.0.0.1:18090) orchestrating ab against two subject
servers (nginx-test :18091 / anginx-test :18092 + static origin
:18093 for the proxy scenario); methodology mirrors bench-m9.sh
(warmup / pinning / sanity retry / cooldown / median + CV). Verified
end-to-end (API flow, run completion, subject cleanup); bilingual
READMEs + example/README pointers; `run/` and `__pycache__`
gitignored.

### High-concurrency crash fix + bench abort (user-reported)

User report: a concurrency-1000 bench run would not finish ("一直在
跑"). Controlled reproduction (subject stderr captured to disk — the
engine had been discarding it): a c=1000 accept burst pushes ~1000
re-arm SQEs in a single dispatch pass, overflowing the 256-entry SQ
ring → the accept-path assert panics the worker → the master does not
respawn a non-clean exit (the documented crash-loop-prevention
deviation, master.rs:49-50) → connections RST → ab aborts (exit 104)
→ the engine's 600s×3 retry cycle made the run look unstoppable.
Fixes: `EventLoop::push` self-recovers from a full SQ (submit + retry —
no silent drops at any push site), `DEFAULT_ENTRIES` 2048, engine
abort (`POST /api/abort` + dashboard button; the Popen wait loop kills
the ab subprocess promptly; partial results kept; phase `aborted`),
subject stderr logging, malformed-round logs with exit code + stderr.
Verified: the crashing load completes 20000/20000 with 0 failures and
all workers alive (no panics); abort lands within ~1s; workspace
663 → 664 (ring-recovery test added).

Demo-site integration (same branch, user request): the dashboard
assets live under `example/www/bench/` (anginx serves them statically
at /bench/); the control plane keeps its standalone mode
(:18090/bench/) and additionally accepts the embedded shape
(`/bench/api/*` aliased to `/api/*`); the dashboard JS uses relative
API paths, so one page works on both mounts with no injection.
`example/conf/nginx.conf` proxies `/bench/api/` → :18090/api/
(prefix replacement, cf. the /v1/ demo); deploy.sh starts the control
plane best-effort; stop.sh stops it (plus leftover bench subject
servers); the demo homepage gained section 6 (可视化压测); test.sh
group I asserts the static pages + the proxied API (65 → 70
assertions); READMEs updated (integration section, port tables,
assertion count).

## Session 21 record (2026-12-29: the http_429 class gap fixed — ISSUES open section empty)

Branch: `fix/issues-roadmap-followup` (local, **not pushed**) — the
fix commit lands here on top of the session-20 commit.

Per user go-ahead ("继续修复开放问题，若有新发现问题可直接修复"),
the last open ledger issue was fixed:

- **http_429 class**: `FT_HTTP_429 = 0x400` (the nginx value — the
  bit was free in anginx's space) + the `http_429` parse token +
  the status arm in `proxy_status_retry_ok`; the session-20
  class-dependent marking already covers 429 via the non-403/404
  failure branch (cf. the free state NGX_PEER_FAILED)
- **Token-table comparison vs vendor**
  (`ngx_http_proxy_next_upstream_masks`): anginx now matches nginx
  except `updating` — deliberately not accepted: it serves the
  proxy_cache stale paths (cache_use_stale & FT_UPDATING) and
  would be inert without a cache module (noted at the constants)
- Tests: the directive-group test extended (http_429 accumulation);
  integration test `proxy_status_retry_429_counts_toward_max_fails`
  (retried 429 → the exclusion window skips A on the follow-up;
  without the status arm the client receives the upstream 429)

Docs synced bilingually in the same commit: ISSUES.md/.zh (open →
fixed; the open section is now empty), ROADMAP.md/.zh (backlog
intro), this file (session-21 record + status bullets). user-guide
needs no change (§8's directive-group row stays accurate).

Verification: workspace **661 tests** all pass (660 → 661: the one
new integration test), clippy --all-targets zero warnings, cargo
fmt clean, comment-language greps 0/0.

## Session 20 record (2026-12-29: upstream health accounting — class-dependent status marking, unconditional failure counting, conditional delivery reset, Complete-path dead-check fix)

Branch: `fix/issues-roadmap-followup` (local, **not pushed**) — the
fix commit lands here on top of the session-19 commit.

Per user go-ahead ("继续处理新开放问题"), the session-19 open
issue (5xx health counting) was fixed after a complete vendor
verification of nginx's free-state machine:

- **Vendor verification** (`ngx_http_upstream.c` +
  `ngx_http_upstream_round_robin.c`): `peer.free` has exactly two
  call sites — `next()` (the retry path: 403/404 → NGX_PEER_NEXT →
  else branch, every other class → NGX_PEER_FAILED → fails++) and
  `finalize_request` (the delivery path: state 0 → else branch —
  delivery never increments; the reset applies only when
  `accessed < checked`, i.e. a re-selection after the failure window
  expired). `next()` runs free(FAILED) **before** the budget/flag
  checks, and every connection-failure site calls it
  unconditionally — connection failures count even when no retry
  follows. Body truncation after complete headers → the copy loop's
  finalize(502) branch — no retry, no count (anginx's
  status-is-none gate already prevents that retry); mid-stream
  failures → no count (anginx marks nothing ✓)
- **Class-dependent status-retry marking** (both retry paths):
  5xx → `proxy_mark_failure` (fails++), 403/404 →
  `proxy_mark_success` (no count — cf. the free state)
- **Unconditional connection-failure counting**: the seven failure
  sites (connect timeout/failure, send timeout/error, read timeout/
  error, premature close, invalid header) now mark before the retry
  gate (cf. next()'s free-before-checks ordering); the
  premature-close block became self-contained (finalize 502 — an eof
  no longer falls through to the INVALID_HEADER retry, matching
  next(FT_ERROR))
- **Conditional delivery reset** (`proxy_mark_success`): the fails
  reset applies on a post-expiry re-selection (re-probe); a
  within-window success (selectable because fails < max_fails)
  keeps the accumulated fails — approximating nginx's
  `accessed < checked` by the failure age at reset time
  (sequential-flow equivalent; residual: nginx refreshes `checked`
  at selection — concurrent-probe exclusivity)
- **BadGateway site**: marks only when `!hdr_done` (header-parse
  failure — cf. next(INVALID_HEADER)); body truncation stays
  uncounted (copy-loop finalize semantics)
- **Complete-path dead-check discovered + fixed**: the buffered
  path's status-retry check never fired — `proxy_parse` takes the
  status line into the Complete product (`sess.status` is None at
  the match arm), so status-class retry was inoperative end-to-end
  (the session-17/18 analysis had assumed the Complete-path check
  live; session 19's streaming-path fix works because NeedMore
  leaves the status in place). The new tests surfaced it (the
  client received the upstream 502/404 despite the flag); the
  check now reads `pc.status`
- **New open issue logged**: `proxy_next_upstream` lacks the
  http_429 class (nginx FT_HTTP_429 = 0x400 + table entry; anginx
  stops at 404) — small fix, but a directive-surface expansion,
  queued for user decision

Regression tests (4): `proxy_status_retry_5xx_counts_toward_max_fails`
(retried 5xx → the exclusion window skips A on the follow-up),
`proxy_status_retry_403_404_not_counted` (404 retry keeps A
selectable — strict alternation reaches it again),
`proxy_mark_success_conditional_reset` (within-window success keeps
fails; post-expiry success resets),
`proxy_connect_failure_counts_with_retry_off` (`proxy_next_upstream
off` — the connect failure still marks; the third request skips the
dead server). Negative-verified: the two integration tests were
observed failing pre-fix (the dead check passed the upstream status
through); the reset/off tests were verified failing against the
pre-fix marking behavior.

Docs synced bilingually in the same commit: ISSUES.md/.zh (health
open → fixed; dead-check fixed row; http_429 open row), ROADMAP.md/.zh
(backlog intro), this file (session-20 record + status bullets).
user-guide §8 needs no change (the health-marking row's "mirrors
nginx" now holds strictly).

Verification: workspace **660 tests** all pass (656 → 660: the four
new regression tests), clippy --all-targets zero warnings, cargo fmt
clean, comment-language greps 0/0.

## Session 19 record (2026-12-29: the four organized issues fixed — streaming status retry, cached-bump gate, args deviation, user-guide §8)

Branch: `fix/issues-roadmap-followup` (local, **not pushed**) — the
fix commit lands here on top of the session-18 doc-organization
commit (one commit for the whole change per the commit-hygiene
rule).

All four issues organized in session 18 fixed per user confirmation
("fix all issues; keep issue 2's passthrough and record the
deviation"):

- **Streaming-path status-class retry** (issue 1): the retry
  decision now also runs where a response starts streaming (the
  `NeedMore`/eligible branch — before the body reaches the
  client), mirroring nginx's header-parse-completion decision
  (`ngx_http_upstream_process_header`: status ≥ 300 → `test_next`
  → `next`, before body relay). Previously only the buffered
  `Complete` path decided; streamed ≥300 responses (headers +
  body split across reads — the common case) went straight to the
  client. Regression test `proxy_streamed_status_retry`: group
  [A: 502 with a 16KB body (> READ_BUF_CAP 8192 → deterministic
  streaming), B: small 200] + the `http_502` class → the client
  gets B's 200; verified to fail with the fix disabled (the test
  genuinely exercises the streaming path, not a vacuous pass)
- **Cached-retry bump gated to single-server groups** (issue 3):
  vendor re-verification — `ngx_http_upstream_next` bumps
  `u->peer.tries` on `cached && FT_ERROR` only; the round-robin
  free branch zeroes `pc->tries` for single-server groups (the
  bump = the stale-reconnect allowance), while multi-server
  groups rely on the tried mask (each peer ≤ one try per
  request). The bump now additionally requires `peer_tries == 1`
  (new `proxy_cached_bump` helper — used by both the budget check
  and the retry carry-over): multi-server budgets stay N
  (rotation ≈ tried mask — N distinct servers for N attempts)
  instead of N+1 (the extra attempt wrapped onto a tried peer).
  The session-17 test assertions are all preserved; new
  regression test `proxy_retry_cached_bump_multi_server_never`
- **proxy_pass variable-args passthrough** (issue 2): kept per
  user decision and recorded as an intentional deviation — nginx's
  variables branch (`ngx_http_proxy_create_request`: the evaluated
  URI is used verbatim, the original args dropped unconditionally)
  vs anginx's passthrough. Documented in the `proxy.rs`
  build_proxy_request comment + the
  `proxy_pass_variable_uri_args_passthrough` test comment + a new
  user-guide §8 row (EN + ZH). No behavior change
- **user-guide §8 priority_limit row** (issue 4): the wrong "no
  priority_limit throttling" / "无 priority_limit 限速" claims
  removed (EN + ZH) — the row now states priority_limit is
  implemented (§7) and restates the PRIORITY deviation as the
  output-frame-queue-ordering residual (nginx orders the
  output-frame queue by rank/rel_weight too — ngx_http_v2.h
  queue_frame; anginx's serialized h2 keys the waiting queue
  only; no byte-level bandwidth allocation on either side)
- **Streaming partial-write session drop fixed** (discovered while
  validating the suite — `proxy_streamed_large_response` flaked
  ~50% under the current host load; A/B-ran it 10× with and 10×
  without this branch's code changes — ~5/10 both ways, so
  pre-existing; the session-17 note had logged a single
  occurrence): the streaming-relay write-CQE handler's
  partial-write branch resubmitted the remainder **without
  restoring the taken `ProxySession`** — the session dropped,
  closing the upstream fd mid-stream, and the next write CQE
  panicked on the session expect (worker thread death → the
  client saw EOF). One-line fix (restore `conn.proxy` before
  resubmitting — cf. the ngx_writev_chain copy loop keeping the
  upstream state across short writes); regression test
  `proxy_stream_write_partial_keeps_session` (fails pre-fix,
  passes post-fix); the flaky test then ran 8/8 green.
- **New open issue logged** (discovered during the vendor
  verification for issue 1): nginx frees the peer with
  `NGX_PEER_FAILED` for every status class except 403/404 (→
  round-robin `fails++` — 5xx counts toward `max_fails`), while
  anginx's status-retry paths mark success (fails reset) for
  every status class. Deferred (ISSUES.md open): full fidelity
  needs class-dependent health marking on both retry paths + a
  review of the delivery-path accounting against nginx's
  finalize/keepalive free semantics; observable only with
  multi-server + status flag + `max_fails` configs

Docs synced bilingually in the same commit: ISSUES.md/.zh (the four
organized issues fixed + the partial-write fix logged; one new open
row), ROADMAP.md/.zh (backlog intro refreshed), this file
(session-19 record + status bullets), user-guide.md/.zh (§8
corrections + new proxy_pass URI row).

Verification: workspace **656 tests** all pass (653 → 656: the three
new regression tests), clippy --all-targets zero warnings, cargo
fmt clean, comment-language greps 0/0.

## Session 18 record (2026-12-29: ROADMAP/ISSUES organization — open issues + follow-up tasks)

Branch state (local, **not pushed**): `fix/issues-roadmap-followup`
(off main) — the doc-organization commit lands here; **code fixes
await user confirmation** (recorded when done).

Analyzed `docs/ROADMAP.md` + `docs/ISSUES.md` per user request and
organized the current open issues and follow-up tasks into both
documents (bilingual). Findings and changes:

- **Session 17's three proxy-fidelity items remain open** (status-class
  retry on the streaming path; proxy_pass variable-args passthrough;
  multi-server tried-mask N+1) — unchanged, still multi-server scope /
  pending a semantics decision
- **New open issue (doc accuracy)**: the user-guide §8 deviations
  table (EN + ZH) states "no priority_limit throttling" / "无
  priority_limit 限速", but the priority_limit DoS throttle **is
  implemented** — §7 body text, code (`priority_budget`
  init/decrement/replenish mirroring ngx_http_v2.c:250/1990/3099) and
  test `priority_limit_dos_throttle` all confirm it. Logged in
  ISSUES.md (open); user-guide is outside this pass's two named docs,
  so the fix is queued for confirmation
- **ROADMAP h2 PRIORITY contradiction clarified against vendor**: task
  pool P2 #15 labeled "bandwidth allocation + priority_limit" landed
  while the long-term backlog said "priority-tree bandwidth allocation
  remains". Vendor check (`ngx_http_v2_queue_frame` in ngx_http_v2.h +
  `ngx_http_v2_waiting_queue` in ngx_http_v2_filter_module.c): nginx
  orders BOTH the output-frame and waiting queues by rank/rel_weight
  (no byte-level bandwidth allocation — rel_weight keys queue order
  only). anginx implements priority_limit + serialized-waiting-queue
  weight ordering; concurrent-frame weight scheduling is not
  replicated (serialized h2 proxy, §8 h2×proxy deviation). ROADMAP
  backlog item reworded; logged in ISSUES.md (fixed)
- **CI remote unblocked**: the ROADMAP external-dependency item is
  updated — git remote configured via SSH, `.github/workflows/ci.yml`
  present, PRs #1–#4 merged; remaining step = confirm Actions enabled
  + ci.yml runs on PR/push (was "awaiting git remote configuration")

Follow-up tasks consolidated in the ROADMAP.md backlog (open issues →
ISSUES.md; `${name}` letter-named variables remain; CI remote
verification; wrk restricted; HTTP/3 / dynamic modules / kqueue
deferred). **No code changed this session** — fixes gated on user
confirmation.

## Session 17 record (2026-12-29: example demo inspection — deploy paths, proxy variable-URI tail, retry bump class gate)

Branch state (local, **not pushed** — awaiting user confirmation):
`fix/example-demo-issues` (off main) — per the new commit-hygiene
discipline, all of this session's work lands as a **single
commit**.

Ran the example demo end-to-end (`deploy.sh` → `test.sh` →
`stop.sh`) and inspected the runtime logs against vendor
nginx-1.27.4 (`scripts/fetch-nginx.sh`); three issues found, all
fixed with regression coverage:

1. **deploy.sh relative paths** — the script `cd`s to the repo
   root, but the cert generation (`openssl req -keyout certs/…`)
   and the large-file generation (`> www/downloads/large.bin`)
   used paths relative to that CWD → they resolved outside
   `example/` (directories don't exist there) → openssl failed
   and `set -e` aborted silently (stderr swallowed by
   `2>/dev/null`). Fixed: `$HERE`-based paths + an explicit
   failure message.
2. **proxy_pass variable-URI location tail leak** — the template
   `…?u=$uri&tag=demo` + location `/var-uri/` produced
   `tag=demox`: anginx appended the location tail after the
   evaluated proxy_pass URI even when the template carried
   variables. Vendor check (`ngx_http_proxy_create_request`,
   ngx_http_proxy_module.c): the variables branch
   (`plcf->proxy_lengths && ctx->vars.uri.len`) copies the
   evaluated URI **verbatim** — no tail, no original args; only
   the no-variables branch appends the tail + args. Fixed: tail
   append gated on the template carrying no variables; demo
   assertion tightened to `tag=demo"` (exact termination).
3. **Upstream retry cached-bump class gate** — a `/slow/x` read
   timeout on the single-server group hit the backend **twice**
   (error.log `upstream retry: attempt 2`): the keepalive-pool
   reuse bump (`peer_tries + reused`) applied to every retry
   class. Vendor check (`ngx_http_upstream_next`): the bump is
   `if (u->peer.cached && ft_type == NGX_HTTP_UPSTREAM_FT_ERROR)
   u->peer.tries++` — **error class only** (stale-keepalive
   silent reconnect); the single-server free branch zeroes
   `tries` and no bump applies to timeout/status → no retry (504
   after one attempt). Fixed: the failure class threaded through
   the budget check + retry carry-over; bump gated on FT_ERROR.
   Demo suite +1 assertion (backend request count = 1 after a
   read timeout).

Verification: both server behaviors reproduced and root-caused
via instrumented builds before fixing; workspace 651 → **653
tests all pass** (+2 regression: integration
`proxy_pass_variable_uri_location_tail_not_appended`, unit
`proxy_retry_cached_bump_error_class_only`); demo suite 64 →
**65 assertions all pass**; clippy --all-targets zero warnings;
cargo fmt clean.

Findings reported but **not fixed** (multi-server scope, invisible
in the single-server demo):

- Status-class retry decision lives only on the buffered
  `Complete` path — responses that start streaming (headers +
  body split across reads — the common case) skip it; nginx
  decides at header-parse completion (`process_header` →
  `test_next`) before body relay
- Variables template without `?`: anginx passes the original args
  through (existing test `proxy_pass_variable_uri_args_passthrough`
  encodes this); nginx's variables branch drops the original args
  unconditionally
- Multi-server cached-error case: anginx's budget allows N+1
  attempts vs nginx's N (the round-robin tried mask gives each
  peer at most one try per request; anginx retry selection has no
  tried mask)

All six findings above (three fixed, three open) are the first
entries of the new issue ledger [`docs/ISSUES.md`](ISSUES.md).

**Development discipline codified** (user directive, this session):
discovered issues — fixed and unfixed — must be recorded in the
dedicated ledger `docs/ISSUES.md` (new, bilingual); and commit
hygiene formalized — after completing changes, review the commit
log, merge/squash redundant commits (ideally one per change set),
message accurate and concise. Codified in CLAUDE.md rule 1 + rule
3 and `docs/development.md`/`.zh.md`; this branch is its first
application (the three fix commits + docs squashed to one).

## Session 16 record (2026-12-28: branch discipline, example first-deploy SIGSEGV root cause + fixes)

Branch state (all local, **not pushed** — awaiting user confirmation):
`docs/branch-discipline` (9ff7bb6, off main) codifies the branch
discipline; `fix/example-first-deploy-smoke` (off main) carries the
two bug fixes + this record.

1. **Branch discipline codified** (user rule, `docs/branch-discipline`):
   new feature / bug-fix work must start on an accurately named
   branch (`feat/`, `fix/`, `refactor/`, `docs/`, `review/<topic>`);
   `main` is ruleset-protected — every change (docs included) lands
   via PR, direct pushes rejected, admins/owner may bypass-merge.
   CLAUDE.md rule 1 + `docs/development.md`/`.zh.md` synced
2. **GitHub infrastructure** (session work, no repo changes): remote
   `origin` (github.com:huism/anginx) connected; main pushed
   (f3f1058..23cd235) with CI green (the earlier ::1-order 502 Test
   failures were already fixed by 793e479); PR #1 (review branch,
   15 commits squashed to 3) created and squash-merged as 6796d6c;
   ruleset investigated — self-approval is impossible platform-wide
   (docs-confirmed), the admin bypass actor already covers the solo
   workflow; required-approvals restored to 1 per user decision
3. **Example first-deploy test failures — root-caused and fixed**
   (user report: 并发 50x/30x → 000, USR1 log reopen failed):
   - Reproduced intermittently (~1/5 full-suite rounds) in the colima
     VM; captured a core dump: **worker SIGSEGV (status 0xb) inside
     glibc `unlink_chunk`** — heap corruption, triggered by a later
     `Slab::insert` malloc; master logged "not respawning" (signal
     death), leaving a live master with a full accept backlog → all
     three test failures shared this single root cause
   - **Root cause**: `register_proxy_read` arms a Read SQE on the
     upstream fd targeting the client conn's `read_buf`; on
     proxy_read_timeout teardown (`close_fd` = close only) the armed
     read survives in the kernel (io_uring holds the socket file);
     when the slow backend finally responds (~3s later) the kernel
     copies the response into the **already-freed** `read_buf` →
     heap corruption. The existing `proxy_read_timeout_504` unit
     test walked this UAF on every run — silently
   - **Fix** (80b60bf): `ProxySession::close_fd` now `shutdown(SHUT_RDWR)`
     before close — the armed read wakes immediately (completes with
     EOF, no late copy), mirroring the established keepalive-idle
     shutdown-first pattern; nginx's epoll model has no equivalent
     issue (deviation noted in the code comment)
   - **Regression test**: `proxy_session_close_fd_wakes_armed_read`
     (socketpair + real io_uring armed read + bounded heartbeat wait;
     RED pre-fix at 3.07s timeout, GREEN post-fix); post-fix e2e:
     **10/10 deploy+test rounds, 64/64 each** (pre-fix ~1/5 failure)
4. **Daemon-mode bind failures made visible** (b43ad5e): the listen
   bind used to happen inside `master::run` (after the daemonize
   double fork) — a port conflict made the spawning process exit 0
   while the daemon child died silently (single "starting" line in
   error.log), and deploy.sh's readiness check could pass through a
   stale same-port instance (false green). Now the bind (and the
   USR2 NGINX-env fd inheritance) lives in `master::init_listeners`,
   called **before daemonize** — mirroring ngx_init_cycle →
   ngx_daemon; failures log via ngx_error and exit non-zero with the
   message on stderr. `MasterParams` carries pre-bound `listeners`
   (the `listen_addrs` field removed; MasterState derives the reload
   rebind list from the listeners)
   - **Regression test**: `daemon_bind_conflict_is_visible` (e2e;
     RED pre-fix — spawning process exited 0)
5. **Verification**: workspace **651/651** (incl. both new regression
   tests); clippy `-D warnings` clean; fmt clean; example fresh
   deploy + smoke 64/64; `cargo clean` + full rebuild cycle exercised
   during reproduction
6. **Pending / next**: push/PR decisions for `docs/branch-discipline`
   and `fix/example-first-deploy-smoke` await the user; external-
   dependency items unchanged (CI remote activation done this
   session — remaining: wrk benchmarking)

## Session 15 record (2026-12-28: example refresh, code review fixes, full comment translation)

Branch state: `main` carries the example refresh (a9d8569 lexer
fix + 23cd235 example update); branch
`review/h2-failover-fd-double-close` (off main) carries the review
fixes and the comment translation — squashed from 15 granular
commits into **3 commits** (fix / refactor / docs) and **pushed to
origin**; merge into `main` awaits the user.

1. **Example site refresh** (main): lexer quoted-string rules
   aligned with nginx `ngx_conf_read_token` (a9d8569), then
   `example/` updated to the current feature set — upstream health
   marking / scheduling, max_ranges, sub_filter, concat, retry
   policy, keepalive pool stats, TLS-h2 proxy demo; `example/test.sh`
   smoke suite extended (23cd235)
2. **Code review of the h2 failover diff** (`/rust-code-review`,
   squashed into the fix commit 0e61800):
   - **P2 fixed**: h2 DNS address-level failover closed
     the upstream fd twice — `ProxySession::close_fd()` now closes
     + resets to -1 (idempotent), Drop routes through it; regression
     tests `proxy_session_close_fd_idempotent_no_double_close` /
     `proxy_session_drop_closes_fd_once`
   - **P3 fixed**: DNS failover now respects the
     `proxy_next_upstream` policy gate (`h2_failover_error_allowed`);
     all three upstream socket-creation sites unified on
     `make_upstream_socket` so an fcntl failure never leaks a
     blocking fd; `ci.sh` fmt-parallel diagnostics
     reachable on failure; user-guide h2 failover policy
     clause bilingual-synced
3. **Comment language sweep** (squashed into the refactor commit
   cd66ade): every code comment in the repo
   translated to English — ~2450 lines across `crates/` (all five
   crates), `scripts/`, `example/` (shell, python, conf), with
   necessity/accuracy review per line; strings / log messages /
   assertion messages deliberately left Chinese (scope boundary).
   Verification after each crate: tests + clippy + fmt; final
   workspace test run 649/649, clippy `-D warnings` clean, fmt
   clean, example deploy + smoke 64/64
4. **Rule updates**: `CLAUDE.md` rule 6 example switched to the
   English `cf.` form; rule 7 broadened from rustdoc-only to
   **all code comments English** (self-check greps widened);
   `docs/development.md` / `.zh.md` synced in the same commit
5. **Pending / next**: review branch pushed to origin (merge into
   `main` awaits the user); external-dependency items unchanged
   (CI remote activation, wrk benchmarking)

## Session 14 record (2026-12-28: candidate task pool fully completed)

**Directive**: develop all ROADMAP candidate task pool items in
order. 18 items across P0/P1/P2/P3, one commit per item:

- **P0 #1–#6** (earlier windows of this session): getopt merged
  short options, status-line streaming parser, chunked trailer
  alignment, keepalive_timeout 0 enforcement, autoindex format,
  directory-301 URI escaping, max_ranges, resolver + UDP DNS
  client, multi error_log + default_server, EMFILE accept
  backoff, benchmark methodology (median rounds + order hedging)
- **P1 #7–#11**: proxy_next_upstream group + upstream health
  marking (single-server groups never count failures — vendor
  fidelity); scheduling algorithms (least_conn/ip_hash/hash/
  random); log_format custom access logs (escape=json fidelity);
  TLS completion (SNI server preference, regex server_name,
  longest-suffix wildcards); listen reuseport (SO_REUSEPORT);
  bonus: `-t` semantic validation
- **P2 #12** variable layer: `variables` module (known-variable
  subset + `${name}`/`$$` forms + config-time validation) wired
  into proxy_pass URI expansion (`?` in template drops original
  query — documented semantics); sub_filter stays literal (vendor
  confirms no variable support)
- **P2 #13** gzip completion: streaming file compression
  (constant-memory incremental deflate through the file-read
  loop; CL dropped → chunked framing + gzip trailer; 206 never
  compressed — vendor status set {200,403,404}); gzip_types
  vendor semantics (`*` sentinel, case-insensitive exact match,
  per-level text/html re-seed, duplicate skip)
- **P2 #14** h2 proxy completion: TLS-h2 proxy (shared rustls
  session via `Arc<Mutex<ServerConnection>>`, stream-task-side
  encryption under single-writer discipline — replaces the 501);
  upstream keepalive pool reuse; async hostname resolution
  (DnsJob + h2_dns_waiters + cache)
- **P2 #15** h2 priority_limit DoS throttle (PRIORITY-frame
  budget, refill on stream open, exhaustion → GOAWAY
  ENHANCE_YOUR_CALM — vendor 1.27 has no byte-level bandwidth
  allocation; ordering keys are the full vendor semantics)
- **P2 #16** sendfile/splice zero-copy: `sendfile on|off`
  directive (nginx default off) gating an io_uring splice path
  (file → pipe → client; fd-position mode — pointer off_in
  returns 0 on 6.8-line kernels, documented + regression probe);
  measured ~4x loopback throughput on 1.4MB files (1200 → 4940
  req/s)
- **P3 #17** installation/packaging: install.sh (nginx prefix
  layout + systemd unit + uninstall), minimal deb (dpkg-deb) and
  rpm (rpmbuild, skipped when absent) scripts — all verified in
  the VM
- **P3 #18** master.rs coverage reinforcement: fork/reap fault
  injection (clean/dirty exit, USR2 new-binary rollback),
  exec_new_binary failure paths, broadcast dead-pid tolerance —
  master.rs 83.61% region coverage; fork-test mutex (waitpid(-1)
  cross-test interference)

**Verification**: `scripts/ci.sh` all 5 steps pass; 639 tests;
bilingual docs synced per commit (user-guide directive rows,
deviation table, install section; conf/nginx.conf stale-comment
fix).

## Session 13 record (2026-12-28: bilingual documentation, English default)

- **Task** (user request): every document gets an English and a
  Chinese version, links must be correct, **English is the default**;
  executed without multi-agent orchestration
- **Structure**: English at the canonical path (README.md,
  docs/*.md, docs/benchmarks/m9-report.md,
  docs/research/nginx-http-parsing.md, example/README.md); Chinese
  renamed to `<name>.zh.md` siblings (git mv, history preserved)
- **Link discipline**: top-of-file language banners cross-link both
  versions; English docs link only to English siblings; Chinese docs'
  internal links rewritten to `.zh.md` targets; a script check
  verified **67 markdown links all resolve**
- **Coverage**: README / CLAUDE / ROADMAP / PROGRESS (full 750-line
  session-log translation) / architecture / development / examples /
  modules / user-guide / m9-report / nginx-http-parsing / example
  README — all bilingual
- CLAUDE.local.md and docs/development-local.md remain
  local-only/untracked (no bilingual counterpart by design)
- Follow-up (same session, user directive): **CLAUDE.md is
  Chinese-only** (English version removed, no banner); **CONTRIBUTING.md
  + CONTRIBUTING.zh.md** (contributor guide) and **LICENSE** (MIT)
  added and linked from both READMEs; fixed a link-rewrite bug from
  the bilingual batch (zh docs' internal links had silently kept
  pointing at English targets — 29 links rewritten, direction audit
  clean)

## Session 12 record (2026-12-28, `docs` branch: program unified as anginx)

- **Rename** (user request): cargo build artifacts unified under the
  name **`anginx`** — history `ioring-nginx` → `iouring-nginx` →
  `anginx`; the repo directory name and internal crate names (`ngx-*`)
  unchanged
- **Sync scope**:
  - `[[bin]] name = "anginx"` (CARGO_BIN_EXE_anginx synced); crate
    description prefixes
  - user-visible strings: version banner `anginx version:
    anginx/x.y.z`, message prefix `anginx:` (config test / startup
    notice), `-h` usage line, **Server header `anginx/x.y.z`**
    (response.rs + built-in error-page signature + test assertions)
  - scripts/demo site: deploy/stop/test/bench-m9, example/www page
    copy, example/conf and conf comments, backend/api.py docstring
  - docs: README/CLAUDE.md/user-guide/examples/m9-report fully
    renamed; PROGRESS historical records keep the old names (history
    traceable)
- **Verification**: ci.sh five steps all pass; demo-site copy
  assertions synced with the rename (test.sh expect items)

## Session 11 record (2026-12-28, `docs` branch: rustdoc fully in English)

- **Task** (user request): analyze and tidy the whole project, polish
  docs — rustdoc content must be **English** and **include
  examples**, and be complete; all changes on the **`docs` branch**
- **Scope & output** (one commit batch per crate; public API docs in
  English + runnable doctests; private implementation comments stay
  Chinese; nginx contrasts kept as "Mirrors nginx ..."):
  - ngx-core (9788249): lib/buf/log/slab, 21 doctests
  - ngx-conf (75b4212): lib/lexer/parser (Token Display added),
    8 doctests
  - ngx-event (416a8cd): lib/ring/listener/timer/signal/echo,
    15 doctests
  - ngx-http six batches (3eccef5 / 2313921 / 15f4166 / 743750a /
    e8f04a3 / 5615f43 / b371e82): the whole parse family (uri/
    http_date/response/chunked/request_line etc.) → gzip/access_log
    (**real bug fixed: $time_local used `.` as separator, nginx uses
    `/` — `27/Dec/2026`**) → proxy/static_mod/modules (incl. the
    public CompiledRegex::new constructor) → builtin + h2 layer
    (frame/hpack/conn state machine) → config.rs public surface
    (HttpConfig/ServerConfig/LocationConfig/ConfigError/parse_http
    example) → http_server.rs public surface (ServerHandle/HttpServer
    constructors and run, etc.)
  - ngx-main (0343b54): cli/config/pid/master/main public surface
    (bin crate without a lib target — examples not applicable)
- **Doctest baseline**: 41 runnable workspace doctests all pass
  (incl. the tokenize→parse→parse_http full chain, HpackDecoder
  roundtrip, H2Conn preface/SETTINGS, CompiledRegex,
  expand_alias_captures, read_range, etc.)
- **Verification**: `scripts/ci.sh` five steps all pass (build/test/
  clippy -D warnings/fmt/release); ngx-http 307 unit tests + 41
  doctests; the workspace-wide 480-test baseline unchanged
- **Branch state**: `docs` ahead of main by 12 commits; merge back
  after user confirmation

## Session 10 record (2026-12-28, test hardening + benchmarking + environment deconstruction)

- **Coverage-driven test additions** (8152e47 / 1b838e8 / 5e51791):
  located uncovered regions via `llvm-cov --json` segments and added
  tests item by item —
  - **fix**: `WritableBuf::clear` only zeroed written without clearing
    the Vec — put_slice append semantics caused misaligned writes
    after reuse (clear the Vec, keep capacity)
  - ngx-core: buf conversions/views/Chain iteration/ReadChain partial
    commits; log level_name all arms + reconfigure edges (open failure
    keeps the old writer / Some→None / (None,None) early return)
  - ngx-http: builtin unit-test module (gzip_filter buffered direct
    path + Vary, sub_filter guard branch group, access_log 0.9
    format); config location-level root/index/cmb/keepalive
    inheritance; try_files literal-path stat + named-missing 500 e2e;
    request-line control chars / malformed version; header
    SpaceBeforeValue NUL / feed_progress post-done semantics;
    content_type all arms
  - baseline 467 → **480**; coverage 91.64% → **92.34%** (the
    remainder is mostly master/main's non-injectable
    fork/kill/signal branches)
- **Benchmark re-measurement + scenario extension** (eccd28e /
  4b8e81f): bench-m9 added E concat (subject side only — vendor
  snapshot lacks the concat module source) / F sub_filter (both sides
  — the snapshot defaults HTTP_SUB=NO, needs a
  --with-http_sub_module rebuild); 3 full runs that day + bisect
  check:
  - **Scenario B 86.1%→~53% investigation**: session-8 starting point
    vs HEAD dual-binary comparison (old ≈ new, a single round reached
    189k) — **no hot-path regression**; the difference is host
    scheduling variance (ab single-threaded + shared 4 vCPU, ±50%
    run-to-run swing)
  - F sub_filter stable at **~97%** across three runs; E concat
    28.5k RPS on par with static small files (materialized merge
    overhead not significant)
  - troubleshooting record: worktree builds sharing CARGO_TARGET_DIR
    pollute the main target cache (old binaries judged fresh by cargo
    fingerprints and not rebuilt) — comparison builds need an
    independent target directory or a clean rebuild afterwards
- **Environment deconstruction** (1ab2cb1, user decision): all
  project scripts/tests/benchmarks switched to **running directly on
  Linux** (native cargo); local-host helpers (wrapper scripts/detail
  docs) **untracked in git** — scripts git rm --cached + gitignore
  (kept locally); ci.sh sheds the wrapper and runs cargo directly;
  example deploy/stop/test shed the local ssh wrapper layer (deploy
  fixed the bind race from stop.sh's async TERM: backend readiness
  wait + smoke retry); all-chain doc wording synced. Follow-up
  additions (user request): CLAUDE.md gained the "platform capability
  check" section — Linux runs everything natively with no VM concept
  interference; non-Linux consults CLAUDE.local.md (may not exist, do
  not invent); repo-wide doc VM wording neutralized (historical
  records rephrased as Linux environment/verification).
  **Verification**: native ci.sh five steps all pass on Linux +
  deploy → test 53/53 → stop full chain

## Session 9 record (2026-12-28, long-term backlog third batch — closing)

- **h2 PRIORITY priority tree** (a9c7e74): `StreamPriority` extended
  (rank/rel_weight) + `stream_priority(id)` — dependency chain walks
  upward (cycle guard 64 levels + unknown dep → ROOT fallback,
  mirrors ngx_http_v2 set_dependency 4799/4806); rel folds down from
  the root `(parent.rel/256)*weight` per level; serial queue ordering
  upgraded (rank ascending + rel_weight descending within a rank —
  mirrors the waiting_queue order); tests ×2 (chained rank/rel,
  cyclic dependency)
- **alias multi-char / brace capture variables** (fb4e03a):
  `expand_alias_captures` upgraded — consecutive digits (`$12` →
  variable 12, not `$1`+"2"), `${N}`/`${NN}` brace forms, `${name}`
  letter names kept literal (no variable-resolution layer yet),
  out-of-range / `$0` → empty; test ×1
- **DNS TTL cache + multi-address rotation** (7cd5df4): `DnsCache`
  (fixed 30s TTL — mirrors resolver valid= semantics; rotation rr +
  expiry eviction + empty-result ignored); the resolver collects all
  addresses (mirrors full getaddrinfo); cache hit connects directly +
  `peer_tries = max(naddrs)` (address-level failover budget — mirrors
  round_robin naddrs); drain picks on cache insert; deviations:
  notification delay ≤100ms (heartbeat polling), h2 stream tasks
  still synchronously resolve the first address; tests ×2 (rotation+
  TTL, hostname cache switch)
- **sub_filter** (e33b2d8 + 3affec3 docs): directive group
  sub_filter/sub_filter_types/sub_filter_once (three-level inheritance
  SubFilterOverride + effective merge, defaults text/html / once on);
  SubFilterModule filter (registered before gzip): Content-Type
  media-range matching (`*` all types), pairwise replacement in
  declaration order, streaming file materialization + CL recompute,
  HEAD not replaced (header_only); tests ×2 + assembly tests updated;
  deviations: materialized synchronous reads, no variable replacement
  (user-guide §8)
- **concat** (32b862d + fee95d6 docs): directive group concat/
  concat_files/concat_unique/concat_delimiter (location level only —
  deviation); ConcatModule CONTENT handler (registration order proxy
  → concat → static): root-relative concatenation (leading `/`
  stripped — the Path::join absolute-path pitfall), unique dedup,
  delimiter spacing, missing 404, CT from the first file / LM newest;
  tests ×2 + assembly tests updated; deviations: materialized merge,
  no ETag (user-guide §8)
- **Long-term backlog assessment closed** (20227ee): structured
  module configuration — keep the "typed fields + module_kv" two-layer
  (modules.md §4.1: Any-slot/GAT analysis); dynamic module loading —
  won't do (Rust has no stable ABI; ModuleRegistry runtime assembly is
  equivalent); kqueue — won't do (io_uring deep coupling,
  refactor-level); HTTP/3 quiche — deferred (UDP transport + QUIC TLS
  + QPACK/h3 milestone-level, ROADMAP with the path forward)
- **Baseline**: 463 → 467; local CI five steps all pass (incl.
  release); troubleshooting record: Vec\<u8\> has no replace_range (a
  String method — splice substitutes); `static_mod::` short paths
  unresolvable (modules submodules need `crate::` full paths)

## Session 8 record (2026-12-28, long-term backlog second batch)

- **upstream dead-connection retry** (9b133f5): `PeerMeta` (attempts /
  peer_tries budget + cached increment — mirrors ngx_http_upstream_next
  line 4413); `proxy_can_retry`/`proxy_retry_next` (error/timeout
  before response headers → rotate to the next peer in the group or
  reconnect the same host; POST/LOCK/PATCH not retried after full
  send — mirrors FT_NON_IDEMPOTENT); start_proxy tail extracted into
  `proxy_begin` (shared dispatch for first try/retry); e2e ×2 (stale
  keepalive silent retry, in-group peer switch on failure).
  Troubleshooting: the first failover test hung — the test's own
  backend thread never sent the signal (not a server defect)
- **multipart range** (82fd8e8): multiple valid ranges → 206
  multipart/byteranges (byte-level against
  ngx_http_range_multipart_header/body: decimal-serial boundaries +
  per-part Content-Type/Content-Range + closing boundary); deviations:
  materialized body (synchronous seek/read) instead of in-file
  segmentation, max_ranges directive not implemented; tests ×2
- **h2 stream-level windows** (856c56a): connection/stream dual-layer
  flow control — sent DATA constrained by min(conn window, stream
  window); receive side: connection overrun → GOAWAY, stream overrun
  → RST_STREAM(FLOW_CONTROL_ERROR) (connection continues);
  INITIAL_WINDOW_SIZE takes effect (new-stream initial value +
  open-stream delta adjustment — mirrors update_stream_window_size);
  tests ×2 + existing cases adapted to dual-window credit
- **h2 PRIORITY scoped scheduling** (cc392fb): PRIORITY frame parsing
  (mirrors the ngx_http_v2_state_priority byte layout: dependency
  bit31 = exclusive, weight = payload[4] + 1; sid 0 / self-loop /
  length validation); H2Shared::take_next_queued serial queue with
  dependency satisfaction + weight preference (cyclic dependency FIFO
  fallback); deviations: no priority-tree bandwidth allocation, no
  priority_limit throttling; tests ×2
- **-g global directives** (19d5201): two cli forms (`-g "v"` /
  `-g"v"` — mirrors getopt if (*p)); `load_with_param` (string
  parsed first — mirrors ngx_conf_param precedence; directives merged
  after the file tree — first-hit lookup → same-named scalar file
  values win, consistent with nginx's later-parse-wins semantics);
  reused on reload (carried by MasterParams/MasterState); tests ×3
- **error_log reload/USR1 reopen** (d91e832): `log::reconfigure`
  (path switch / level update; same path does not reopen); error_log
  directive parsing (path + optional level); startup directive takes
  precedence over -e; reload re-applies (inherited by worker fork);
  master USR1 reopens its own error_log by path (mirrors
  ngx_reopen_logs); deviation: multiple directives — only the first
  takes effect; tests ×2
- **≥300 status streaming relay** (8ba2f7e): streaming eligibility
  drops the status < 300 gate (mirrors the copy loop not checking
  status codes; proxy_intercept_errors default off — upstream error
  bodies pass through); buffered fallback retained for bodyless
  statuses / 0.9; e2e ×1
- **terminate escalation** (c4b976f): MASTER_SIGNALS gains SIGALRM
  (signalfd carries setitimer(ITIMER_REAL) → the ngx_sigalrm
  mechanism); TERM first activation arms 50ms backoff → SIGALRM tick
  delay *= 2 re-sends TERM → delay > 1000 one-shot SIGKILL fallback;
  deviation: no sigio count cap; test ×1
- **Baseline**: 444 → 459; local CI five steps all pass (incl.
  release); docs synced (ROADMAP M4/M5/M7/M8 notes + remaining list,
  user-guide §5/§8, modules untouched)
- **Demo site example/** (session 8 addition — user request "sample
  website/API + one-click deploy + feature tests"):
  - example/deploy.sh one-click deploy (environment check → release
    build → self-signed certs / 1MiB large file → python3 backend →
    -t check → -d start → readiness self-check); stop.sh idempotent
    stop; test.sh **all 53 assertions pass** (A–H: static caching /
    Range+multipart download / gzip / routing & location / proxy &
    upstream pool / timeouts / limits / h2c+TLS / connections &
    concurrency / access_log + USR1 / HUP); README feature map
    (feature → how to try → expectation)
  - Two real bugs found and fixed by the demo: **duplicate
    Content-Length on HEAD responses** (c05e723 — the static path
    already pushed CL, the HEAD branch pushed it again); **regex
    location alias rejected at config time contradicting the
    implemented capture expansion** (47b4ec8 — the M9 leftover
    validation was not updated with feature bc54219)
  - Troubleshooting: ssh background processes need full fd detachment
    (`cd && nohup … &` compound-command backgrounding makes the sub
    shell hold the ssh pipe and hang — nohup on its own background
    line + stdin/out/err fully redirected); `pkill -f` self-matching
    this shell's command line ([x] bracket avoidance); macOS bash 3.2
    requires `${var}` braces when a multi-byte character follows a
    variable name

## Session 7 record (2026-12-28)

- **Chunked response send** (commit 5867840, closing the streaming
  trio):
  - `ChunkDecoder` (chunked.rs): Size/Data/Crlf/Done incremental
    state machine + CRLF cross-feed tail accumulator (≤2-byte
    truncation — two troubleshooting episodes: CRLF split deadlock /
    tail accumulation overrun misjudged as InvalidDelimiter);
    `StreamFraming` enum {Length/Chunked/UntilClose} unifies streaming
    proxy delimiting
  - proxy streaming relay extended: upstream chunked → incremental
    decode re-encoded as client chunked; UntilClose → EOF-delimited +
    client chunked trailer
  - Tests: proxy_streamed_chunked_upstream,
    proxy_streamed_until_close_large + decoder unit tests (properties
    against decode_chunked); baseline 429
- **h2c proxy_pass** (M7 501 deviation fix — dedicated stream task
  architecture):
  - **Architecture**: `Task::H2Stream` dedicated slab task carries the
    per-stream upstream state machine (mirrors the ngx_http_v2 stream
    → ngx_http_upstream binding); `H2Shared{busy, active, queue,
    abort}` single active stream + queued serialization;
    single-writer discipline — while busy, conn-task frames enter
    pending_frames flushed by the stream task; **SETTINGS lead
    channel** (lead_frames: first-feed frames flushed by the stream
    task before its first write — RFC 7540 §6.5)
  - **State machine**: Connect → UpstreamWrite → UpstreamRead →
    ClientWrite ping-pong; Complete single-read fast path (small
    response in one HEADERS+DATA — troubleshooting: proxy_parse's
    Complete arm takes status and must be handled before the hdr_done
    branch); h2_error_frames / RST_STREAM abort (new
    H2Event::StreamReset) / GOAWAY semantics
  - **Deviations** (recorded in user-guide §8): h2c only (TLS-h2
    proxy → 501, the rustls writer belongs to the conn task);
    per-stream dedicated upstream connection (no pool reuse);
    synchronous resolve; DATA without stream-level window
    enforcement; single active stream (concurrent requests queued)
  - Troubleshooting: e2e empty-response root cause = SETTINGS delayed
    past stream frames by the busy branch (nghttp2 requires SETTINGS
    as the first frame) — lead_frames channel + dispatch-deferred
    spawn fix; test assertion `:status: 200` should be `HTTP/2 200`
    (curl -i presentation difference); the two-stream test needs a
    multi-connection backend (spawn_backend_n — per-stream dedicated
    upstream connections)
  - Tests: h2c_proxy_pass, h2c_proxy_queued_streams;
    rst_stream_closes_stream adapted to the StreamReset event;
    baseline 429 → **431** all pass; clippy/fmt zero warnings
- **USR2 binary upgrade** (M8 deviation fix — mirrors
  ngx_exec_new_binary + ngx_add_inherited_sockets):
  - master USR2 → rename pid file to `.oldbin` → fork → child sets
    `NGINX=<fd>;` environment → exec self (full argv); the new master
    detects the NGINX environment → inherits listen fds (no rebind —
    old and new generations share the same open file description,
    kernel distributes accept) → forks its own workers + rewrites the
    pid file
  - Reaping: the new binary exiting early → `.oldbin` rename rolled
    back (mirrors the ngx_reap_children reaping branch); old
    generation exits → `.oldbin` cleaned
  - Upgrade-chain e2e: USR2 → new pid takes over → service
    continues → old generation WINCH+QUIT → `.oldbin` cleanup → new
    generation keeps serving (usr2_binary_upgrade_handoff)
  - Troubleshooting: execv EFAULT — argv[0]'s OsStr::as_bytes has no
    NUL terminator (kernel over-read); switched to std Command::exec
    (argv/env construction handled by std)
  - Deviations (user-guide §8): single listener; no upgrade lock;
    argv[0] not PATH-resolved
- Remaining backlog: h2 PRIORITY scheduling, CI remote-ization, wrk
  benchmarks (security policy limits, ab retained)

## Session 6 record (2026-12-27)

- **Module plug-in refactor** (aligning with nginx's core strength;
  commits 9910a11 + 139f678 + docs commit):
  - **Module infrastructure** (`modules/mod.rs`, mirrors
    ngx_module_t/ngx_command_t/ngx_modules[]/phase engine): the
    `HttpModule` trait (command table + phase handlers +
    apply_command + method-support declaration), `CommandDef{name,
    contexts}` (Http/Server/Location three context levels),
    `ModuleRegistry` (order preserved = same-phase execution order),
    phases `Phase{PreAccess, Access, Content}` + `PhaseOutcome{Next,
    Response, Proxy}` + filter chain `FilterHandler` + LOG chain
    `LogHandler`; `PhaseCtx/FilterCtx/LogCtx` read-only contexts
  - **Built-in module split** (`modules/builtin.rs`): 7 modules in
    assembly order core→ssl→access_log→gzip→try_files→proxy→static;
    `default_modules()`/`default_registry()` assembly entry points;
    proxy decision/transport split — `ProxyPlan` (pass/uri/timeouts)
    executed by the http_server io_uring state machine
  - **Config-layer registry dispatch** (`config.rs`): unknown
    directive → `ConfigError::UnknownDirective` (mirrors the nginx
    EMERG; the former "warn and ignore" retired);
    `parse_http_with`/`parse_server_with`/`parse_location_with`
    custom-registry entry points; `HttpConfig.module_kv` custom conf
    extension slot (void* slot transitional stand-in, deviation D2)
  - **http_server phase engine**: `run_phases` resolved at header
    completion (PreAccess→Access→Content progression, first non-Next
    terminates; all Next → 404); resolution products stored on the
    conn (pending_plan/pending_resp), body exhaustion `body_complete`
    dispatches proxy/finalize; method validation via
    `accepts_any_method_for` (no proxy → 405); the LOG phase's three
    paths (finalize/validation failure/upstream failure) unified in
    `run_log_phase`
  - **Tests**: module units (registry contract / context dispatch /
    phase order / removal behavior) + assembly integration
    `tests/modules_assembly.rs` ×6 (DemoModule example:
    directive→module_kv→filter header / Access short-circuit 503 /
    removing static→404 / removing a module→unknown directive /
    unassembled directives unavailable / ordering semantics);
    baseline Linux 391 → **404** all pass; clippy/fmt zero warnings
    on both sides
  - **Docs**: `docs/modules.md` added (mapping table + authoring
    guide + assembly/removal operations + deviation record D1–D6);
    architecture.md module-system decision landed; user-guide
    deviation table +2 rows; README link
  - Troubleshooting: `req.map(|r| run_log_phase(...))` double Option
    — when the map closure returns an Option, flatten/match direct
    return is needed (E0308 detour; lesson: when changing an inner
    function's return type, check the outer combinator semantics)
- **Backlog small-item batch** (user: "keep going to the next step
  until everything is done"; commit sequence 7ef2252..709b073):
  - upstream weighted round-robin (rr_pick faithfully ports
    ngx_http_upstream_get_round_robin_peer; equal weights = the
    original modulo behavior)
  - chunked request surplus bytes after the terminator kept and
    re-fed (M9 pipelining deviation fix; decode_chunked consumption
    position continues into pipeline_buf)
  - QUIT in-flight drain (draining: stop accepting + idle closes
    corresponding to ngx_close_idle_connections + no reuse after
    request completion + exit when the slab empties; Slab::remove_if)
  - worker_connections enforcement (events block parsing; over-limit
    close after accept + warning, mirrors ngx_get_connection)
  - SNI multi-certificates (SniResolver: exact / first-label wildcard
    / default fallback; rcgen three-cert DER assertion test)
  - -d daemon mode (ngx_daemon double fork/setsid/stdio redirection)
  - WINCH noaccept (workers stop accepting, in-flight served; master
    broadcast; USR2 upgrade handover semantics; the USR2 body itself
    left as a deviation)
  - async DNS (dns-resolver thread + dns_waiters pending queue +
    heartbeat-polled collection — M5.1 blocking deviation fix;
    deviation: non-event wakeup ≤100ms)
  - h2 connection-level flow control (send_window chunking/holding/
    resuming + recv window enforcement + MAX_FRAME 16384; PRIORITY
    accepted-but-unscheduled deviation)
  - **streaming proxy relay** (CL framing scope, mirrors
    ngx_http_upstream copy: chunk direct delivery to the client
    ping-pong; chunked/UntilClose/≥300/0.9 buffered fallback;
    upstream fd pooling conditions retained; r->sent via the
    sent_bytes hint)
  - **streaming static files** (io_uring async reads with chunked
    delivery — M4 synchronous-read deviation fix: StreamedFile +
    FileReading state machine ping-pong + Range SQE tail bound + gzip
    mutual-exclusion fallback + h2 materialization + HEAD headers
    only + log r->sent semantics)
  - test baseline 404 → **421** (new e2e/integration/unit tests)
- **Product rename** (user request): `ioring-nginx` →
  **`iouring-nginx`** global replacement — built binary name
  (`[[bin]] name`), version banner, Server response header,
  README/CLAUDE.md/docs/scripts/conf all synced; historical records'
  old crate names replaced as well; the rename record appended to the
  host's ~/Desktop/README.md (append-only constraint)

## Session 5 record (2026-12-27)

- **Crate rename & warning zeroing**: `crates/iouring-nginx` →
  `crates/ngx-main` (4974bf5, product binary name iouring-nginx
  retained); host-side dead_code silenced per platform (c98961c);
  background code review (three-commit correctness verification:
  location faithful to ngx_http_core_location, rename references
  consistent, cfg_attr doesn't affect the Linux baseline) + trailing
  newline nit (2e45757)
- **Test system completion** (this session's main body):
  - **Fuzz testing** (stable PRNG, no nightly dependency): ngx-conf
    `tests/fuzz.rs` (5 tests × 6 seeds × 4 generators: random text /
    semi-structured / adversarial / arbitrary-bytes lossy-UTF8;
    4ad1842); ngx-http `tests/fuzz_parsers.rs` (16) +
    `tests/fuzz_protocol.rs` (16): random parser feeding / property
    regressions / round-trip consistency / decision matrices (7281f19)
  - **Fuzz found and fixed 2 real bugs**:
    ① ngx-conf recursive-descent deep-nesting stack overflow →
    `MAX_NESTING_DEPTH=512` + `ParseError::NestingTooDeep` (680d330;
    deviation record: nginx's iterative state machine has no such
    limit)
    ② ngx-http h2 frame R-bit check used the wrong byte bit (checked
    buf[8]'s top bit; should be the Stream Identifier's first-byte
    MSB) → legal stream_id ≥ 0x80 wrongly rejected; fixed to mask
    semantics against vendor `ngx_http_v2.h:333 parse_sid` (ffdccfc)
  - **Coverage reinforcement**: signal ×3 (mask_only / all signal-name
    arms / empty-mask signalfd, 6906f08); status_line boundary shapes
    ×1 (major>99 / space between code / no-text LF / EOF, 0733520);
    master units ×5 + e2e ×5 (prefix correction / defensive paths /
    reload early exit and three failure paths / respawn & crash no-
    respawn / USR2-WINCH deferred / reload port rebind and
    keep-old-on-failure / pid create-new-remove-old, cde39a8)
  - **Coverage toolchain & baseline**: llvm-tools-preview +
    cargo-llvm-cov (installed on Linux, record appended to the host's
    ~/Desktop/README.md); **TOTAL 93.28% lines / 92.66% regions /
    95.27% functions; all files ≥85%** (lowest buf.rs 86.77%; the
    remainder is non-injectable OS error branches and defensive dead
    code). Test baseline Linux 337 → **391**
  - Semantics verification output: HTTP/0.9 three shapes (no version
    string legal / non-GET rejected / explicit HTTP/0.9 rejected —
    vendor sw_first_major_digit only '1'-'9'); header value trim is
    spaces only (vendor sw_space_after_value); leading line space →
    INVALID_HEADER (vendor sw_start ch<=0x20)
- **Docs**: `docs/examples.md` added (14 feature example groups:
  config + verification commands + nginx source contrast; §3 location
  precedence smoke-verified on a real server — all five match levels
  hit expectations); development.md testing section + platform-limit
  correction (4 host-testable crates); README tree/doc links
  completed; user-guide §9 baseline update
- Example-doc self-corrections: h2c is preface auto-detection (no
  listen http2 flag); `~*` only affects location matching — file
  lookup stays case-sensitive (against nginx; the first smoke run's
  404 was caused by lowercase example filenames — not an
  implementation bug)

## Session 4 log (2026-12-27)

- M5.1–M5.5 five commits (see above); each step ran the full Linux
  test suite + clippy -D warnings
- Semantics verification: vendor ngx_http_proxy_module.c
  (create_request/set_vars/eval line 1141), ngx_http_upstream.c
  (connect/keepalive modules)
- Fixes: keepalive request-cycle residue (pending_request not cleared
  → the second request wrongly entered the body phase); validate
  method 405 vs proxy admission ordering

Reference research doc: **docs/research/nginx-http-parsing.md**
(parsing semantics fully verified)

## M4 completion record (2026-12-27)

- **Request bodies**: CL body phase (consume offset distinguishes
  header/body; discard semantics counts without storing) +
  client_max_body_size (three-level inheritance, k/m suffixes, 413)
- **access log**: combined format (mirrors ngx_http_log_request), 4k
  buffering, heartbeat fallback flush, logged after response written
- **Static enhancements**: full conditional-request group (IMS
  exact/INM/IM/IUS → 304/412), Last-Modified always sent, ETag
  ("%xT-%xO" format), single-range Range (206/416, ngx_http_range_parse
  rules checked one by one), directory-without-trailing-slash 301,
  autoindex, alias (prefix replacement), try_files ($uri/$uri/ =CODE
  /uri)
- **error_page**: internal page (err_status always-override
  semantics) / status override / external redirect, three-level
  inheritance, recursion guard (mirrors recursive_error_pages off)
- **gzip**: decision chain (AE q-value / type / length) + flate2
  execution + three-level directive-group merge
- **http_date.rs**: IMF-fixdate parsing (inverse of ngx-core
  civil_from_days)
- **Parsing pipeline extensions**: HeadersParser/RequestParser
  feed_progress (consumption progress — the body phase depends on
  it); build_response split into validate_request/serve_response/
  finish_request (mirrors nginx's header-phase / handler-phase
  timing)
- **CI**: .github/workflows/ci.yml (ubuntu-latest x86_64 and dev
  environment aarch64 dual-arch; build/test/clippy -D warnings/fmt);
  awaiting remote configuration
- **Moved to M5**: chunked send/receive, io_uring async file reads,
  pipelining, full location matching

## M3 completion record (2026-12-27)

- **Parsing layer** (pure logic, host-testable): request-line state
  machine (26 tests), header-line state machine (14), composite
  pipeline (8), URI normalization (15), response construction (8),
  HTTP config (8), static module (5) — semantics all verified
  against vendor/nginx-1.27.4 source
- **http_server** (Linux only, 15 Linux-verified integration tests):
  accept/read/parse/validate/respond/keepalive full pipeline +
  signalfd stop signals; bin Run-mode integration (http block parsing
  → HttpServer → event loop)
- **Semantics bugs fixed within the session**:
  1. HTTP/0.9 request-line completion = request completion (no header
     phase) — the composite parser once waited forever for a header
     blank line on 0.9 (commit `04620da`)
  2. Validation order: in nginx Host/TE/CL are decided during header
     processing, before the handler-phase method 405 (POST+CL:5 → 400
     not 405)
- **M3 simplification decisions** (moved to M4/M5): chunked
  send/receive, request body reads, pipelining, async file reads,
  full location matching, multi-listener
- End-to-end smoke (bash /dev/tcp on Linux): GET/HEAD/404/0.9/SIGTERM
  graceful stop

## M2 completion record (2026-12-27)

- echo server framework: single-shot chained accept + getpeername +
  Connection state machine (Reading/Writing) + take-out-modify-
  reinsert + heartbeat stop mechanism
- **Major pitfall discovery & fix** (details in architecture.md
  decision record):
  1. kernel 6.8 accept ABI change (multishot flag moved to ioprio) →
     crate/liburing old layout EINVAL → switched to single-shot
     chained
  2. timer API dangling pointer (local Timespec) → explicit
     &Timespec + heap-object discipline
  3. UnsafeCell no-alias discipline + thread confinement Send/Sync
- 5 integration tests: single client / multi-round same connection /
  50 concurrent / 256KB / slot reuse

## Completed (session 1)

- [x] M0: git repo, doc system, scripts (fetch-nginx/vm-setup/dev)
- [x] M0: cargo workspace skeleton (5 crates)
- [x] M0: Linux environment set up successfully (aarch64 Ubuntu
      24.04, kernel 6.8.0) — environment setup notes recorded in
      local docs (untracked) and the host's Desktop/README.md
- [x] M1: ngx-core buffer/chain (Buf/WritableBuf/Chain/ReadChain, 11
      tests)
- [x] M1: ngx-core logging (levels mirror ngx_log.h, timestamp/line
      format, macros)
- [x] M1: ngx-conf lexing + directive-tree parsing (21 tests)
- [x] M1: bin command line (-c/-p/-e/-t/-q/-v/-V/-h) + config loading
      (20 tests)
- [x] M1: ngx-event ring/timer/signal code (io-uring crate API via
      source research)
- [x] Decision record: io-uring crate (tokio-rs 0.7.x), Bytes+Vec
      chain design, per-task Timeout, signalfd approach
      (architecture.md)
- [x] M1: ngx-core slab (cookie object table: index+generation, 6
      tests)
- [x] M2 prep: listener.rs (bind/accept/non-blocking/echo, 5 tests) +
      design doc
- [x] M0: Linux toolchain initialization complete (build-essential +
      rustup 1.101.0 + io_uring probe passed)
- [x] **M1 verification: full cargo test on Linux passed (74
      tests)**, fixes in commit `fix: ngx-event Linux verification
      fixes` (push unsafe contract, Timeout expiry res=-ETIME
      semantics, AsRawFd, listener syntax)
- [x] M3 research: docs/research/nginx-http-parsing.md (nginx HTTP
      layer design essentials)

## Session log

### 2026-12-27 session 1 (initialization)

- Environment survey: macOS 26.7 arm64, no Docker tooling; confirmed
  io_uring is Linux-only
- User decisions: language **Rust + io-uring crate**; dev environment
  **local Linux environment**
- Downloaded nginx 1.27.4 reference source into
  `vendor/nginx-1.27.4/` (gitignored)
- Initialized the git repository (main branch)
- Established the doc system: README, CLAUDE.md,
  docs/{ROADMAP,PROGRESS,architecture,development}.md
- Commits: `docs: project initialization...`, `build: workspace
  skeleton...` (see git log)
- Linux tools being installed; initialization continues next session

### 2026-12-27 session 1 (cont.: Linux environment setup & M1 verification)

- Linux environment set up successfully; setup notes recorded in
  local docs (untracked) and the host's Desktop/README.md
- Toolchain on Linux: kernel 6.8.0-117, rustup stable 1.101.0,
  io_uring probe passed
- dev.sh fix: cargo wrapper (`dev.sh test` once hit the bash builtin
  test command)
- **M1 full verification passed: all 74 tests on Linux**. Fixes:
  - `EventLoop::push` → unsafe fn (io_uring safety contract
    documented)
  - Timeout expiry CQE res = -ETIME (not 0); cancel = -ECANCELED
  - ring_fd uses IoUring AsRawFd; listener syntax/cast fixes
- M2 prep complete: slab (cookie table), listener (bind/accept
  verified), M2 design doc, M3 research report
  (docs/research/nginx-http-parsing.md)

### 2026-12-27 session 1 (cont. 2: M2 echo server & the ABI pitfall)

- echo server framework completed and Linux-verified (all 79 tests
  pass): single-shot chained accept, Connection state machine,
  keepalive echo, 50 concurrent, 256KB large transfer, graceful stop
- **kernel 6.8 accept ABI pitfall**: diagnostic path = echo hang →
  thread wchan (io_cqring_wait) → liburing C control experiment
  (ruling out the crate) → downloaded mainline v6.8
  io_uring/net.c, found the io_accept_prep validation → confirmed the
  multishot flag moved to ioprio while crate/liburing 2.5 kept the
  old layout → switched to single-shot chained
- **timer dangling-pointer pitfall**: local Timespec destructed
  before submission → API changed to explicit &Timespec + heartbeat
  timespec moved to a Box heap object
- Architecture doc updated: decision record table +4 entries
  (single-shot, take-out-modify-reinsert, UnsafeCell discipline,
  thread confinement)

### 2026-12-27 session 2 (M3 complete: runnable HTTP/1.1 static serving)

- ngx-http parsing layer complete (pure logic, 86 tests): request
  line/headers/composite pipeline/URI normalization/response/config/
  static module; semantics checked item by item against
  vendor/nginx-1.27.4
- http_server complete (Linux only): full HTTP connection pipeline +
  signalfd stop signals; bin Run-mode integration (http block →
  HttpServer → run; -p prefix root resolution)
- Linux verification: 180 tests all pass + clippy zero warnings +
  bash /dev/tcp end-to-end smoke (GET/HEAD/404/0.9/SIGTERM)
- Fixed within the session: 0.9 without a header phase (composite
  parser wait-forever bug), validation order (header-phase semantic
  errors before handler-phase 405), read_buf boxing, request_line
  ASCII-check idiom, ngx-conf unused dependency removal
- Commits: `04620da` (0.9 fix), `21e42ef` (http_server feat),
  `fb47a93` (chore cleanup) + this docs commit

### 2026-12-27 session 3 (M4 complete: all advanced HTTP features)

- Committed feature by feature (each verified against
  vendor/nginx-1.27.4 source):
  - `ef4cdc8` access log (combined + 4k buffered writes)
  - `6b2eb0e` static enhancements (full conditional-request group /
    Range / directory 301 / autoindex / etag)
  - `bbd6464` error_page (internal page / override / external
    redirect + three-level inheritance)
  - `e865cfa` request body discard (body phase +
    client_max_body_size)
  - `1e61fba` alias (prefix-replacement mapping)
  - `c617742` try_files ($uri/$uri/ =CODE /uri fallback)
  - `200b917` gzip (decision chain + flate2 + three-level
    directive-group merge)
  - `2ebcc49`/`890d14c` fmt cleanup + CI workflow
- Semantics fixes within the session: etag format includes quotes
  (mirrors "%xT-%xO"), AE q=0 parsing, $uri/ double-slash escape,
  try_files last argument not stat-ed (vendor handler loop checked
  line by line), HEAD unified handling extended (304 exception)
- Test growth: Linux 180 → 235 (http 101 → 156); clippy
  --all-targets zero-warning baseline established
- M4 wrap-up: remaining items (chunked send/receive / async file
  reads / pipelining / radix tree) moved to M5 to be designed with
  the streaming architecture

### 2026-12-27 session 4 (cont.: M6 TLS, M7 HTTP/2, M8 process model)

- M6 TLS (`29baef3`): rustls + io_uring handshake state machine;
  three semantics solidified during debugging (pump exits on empty
  in_buf / Finished same-packet plaintext drained immediately /
  writer() queues before write_tls); TLS e2e ×2
- M7.1 (`230edaf`): h2 frame layer + H2Conn pure logic ×18
  (host-testable)
- M7.2 (`ad883ee`): http_server h2 integration — h2c detection + TLS
  ALPN h2 + self-contained HPACK; e2e ×4 (curl driven)
- **HPACK deep-dive record**: the hpack 0.3 crate encoder not
  interoperable (table entry 15 error + index collisions) →
  self-built; curl POST timeout root cause = integer escape
  continuation-byte weight wrongly starting at 2^7 (confirmed
  shift=0 against vendor ngx_http_v2_parse_int); static table checked
  item by item against ngx_http_v2_table.c (61 entries, no :status
  503, includes accept-ranges/content-location — differences from
  common RFC recollections verified); TLS ALPN failure root cause =
  preface fed to feed without stripping → GOAWAY (new feed_h2_tls
  accumulate-and-strip path added)
- Test growth: Linux 282 → 309 (http 200 → 230); clippy/fmt clean;
  scripts/ci.sh local CI all pass
- M8 (`ef00128`): master/worker fork model + signal control
  (QUIT/TERM/HUP reload/USR1 reopen) + pid file + `-s` option; worker
  signal semantics split; e2e ×5 (pgrep counting / reload taking
  effect / log rotation)
- Test growth: Linux 309 → 326
- M9 (`a3fbea6`/`5cae1bf`/`77054d2`/`5318676`/`39467bd`/`8044c36`):
  benchmarks (ab vs nginx 1.27.4: 84%–98%), user manual, CI
  completion (release artifact step), close_notify, location
  =/~/~*/^~ matching, pipelining — **milestones M0–M9 all
  complete**; architectural leftovers moved to the long-term backlog
- Test growth: Linux 326 → 336 (http 240); host-side pure logic 179

# Issue ledger

> 🌐 **English** (default) | [中文](ISSUES.zh.md)

> **Discipline (user rule, 2026-12-29)**: every issue discovered
> during development — **whether fixed or left unfixed** — is
> recorded here. This file is the canonical tracker; the narrative
> lives in the [`PROGRESS.md`](PROGRESS.md) session record. Newest
> first. Status: **fixed** (landed on a branch/session) or **open**
> (deferred — reason/scope noted).

## Open (not fixed)

| Date | Issue | Why deferred | Detail |
|------|-------|--------------|--------|
| 2026-12-29 | Upstream health counting for status-class retries: nginx frees the peer with `NGX_PEER_FAILED` for every class except 403/404 (`ngx_http_upstream_next` → round-robin `fails++` — 5xx counts toward `max_fails`), while anginx's status-retry paths mark success (fails reset) for every status class | surfaced during session-19 vendor verification; full fidelity needs class-dependent health marking on both retry paths + a review of the delivery-path accounting against nginx's finalize/keepalive free semantics; observable only with multi-server + status flag + `max_fails` configs | [session 19](PROGRESS.md) |

## Fixed

| Date | Issue | Landed | Detail |
|------|-------|--------|--------|
| 2026-12-29 | Streaming-relay partial-write branch dropped the taken `ProxySession` on resubmission — the upstream fd closed mid-stream and the next write CQE panicked on the session expect (worker death; the root cause of the load-dependent `proxy_streamed_large_response` flake — ~50% under the current host load, A/B-verified pre-existing to this branch) | branch `fix/issues-roadmap-followup` (session 19) — one-line restore of `conn.proxy` before resubmit (cf. the ngx_writev_chain copy loop keeping the upstream state across short writes); regression test `proxy_stream_write_partial_keeps_session` (fails pre-fix) | [session 19](PROGRESS.md) |
| 2026-12-29 | Status-class proxy retry decision lived only on the buffered `Complete` path — responses that start streaming (headers + body split across reads, the common case) skipped it; nginx decides at header-parse completion (`process_header` → `test_next`) before body relay | branch `fix/issues-roadmap-followup` (session 19) — the check now also runs at streaming start (before the body reaches the client); regression test `proxy_streamed_status_retry` | [session 19](PROGRESS.md) |
| 2026-12-29 | proxy_pass variables template without `?`: the original request args are passed through; nginx's variables branch drops the original args unconditionally | branch `fix/issues-roadmap-followup` (session 19) — resolved as an **intentional deviation** per user decision: passthrough kept; recorded in the `proxy.rs` build_proxy_request comment + the test comment + user-guide §8 (new row) | [session 19](PROGRESS.md) |
| 2026-12-29 | Multi-server cached-error retry: anginx's budget allowed N+1 attempts vs nginx's N (the round-robin tried mask gives each peer at most one try per request; anginx retry selection has no tried mask) | branch `fix/issues-roadmap-followup` (session 19) — the cached bump is now gated to single-server groups (`proxy_cached_bump`: `peer_tries == 1`, in both the budget check and the retry carry-over); multi-server budget stays N (rotation ≈ tried mask); regression test `proxy_retry_cached_bump_multi_server_never` | [session 19](PROGRESS.md) |
| 2026-12-29 | user-guide §8 deviations table (EN + ZH) claimed "no priority_limit throttling" / "无 priority_limit 限速", but the priority_limit DoS throttle **is** implemented — §7 body text, code (`priority_budget` init/decrement/replenish mirroring ngx_http_v2.c:250/1990/3099) and test `priority_limit_dos_throttle` all confirm it | branch `fix/issues-roadmap-followup` (session 19) — §8 row corrected (EN + ZH): priority_limit implemented; the PRIORITY deviation restated as the output-frame-queue-ordering residual (nginx orders the output-frame queue by rank/rel_weight too — ngx_http_v2.h queue_frame; anginx's serialized h2 keys the waiting queue only) | [session 19](PROGRESS.md) |
| 2026-12-29 | `example/deploy.sh` relative paths — certs / demo large file written outside `example/` (resolved against the repo-root CWD); `set -e` aborted silently (stderr swallowed by `2>/dev/null`) | branch `fix/example-demo-issues` (session 17) | [session 17](PROGRESS.md) |
| 2026-12-29 | proxy_pass variable-URI templates appended the location tail after the evaluated URI (`/var-uri/x` → `tag=demox`); nginx uses the evaluated URI verbatim (variables branch of `ngx_http_proxy_create_request`) | branch `fix/example-demo-issues` (session 17) | [session 17](PROGRESS.md) |
| 2026-12-29 | upstream retry cached-connection bump applied to every retry class — a single-server group retried read timeouts (2 backend hits for one client request); nginx gates the bump on `FT_ERROR` only | branch `fix/example-demo-issues` (session 17) | [session 17](PROGRESS.md) |
| 2026-12-29 | ROADMAP internal contradiction on h2 PRIORITY: task-pool P2 #15 labeled "bandwidth allocation + priority_limit" landed while the long-term backlog said "priority-tree bandwidth allocation remains" — clarified against vendor: priority_limit + waiting-queue weight ordering landed; nginx orders output-frame AND waiting queues by rank/rel_weight, full concurrent-frame weight scheduling not replicated under the serialized h2 proxy architecture | branch `fix/issues-roadmap-followup` (session 18) | [session 18](PROGRESS.md) |
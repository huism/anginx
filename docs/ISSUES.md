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
| 2026-12-29 | Status-class proxy retry decision lives only on the buffered `Complete` path — responses that start streaming (headers + body split across reads, the common case) skip it; nginx decides at header-parse completion (`process_header` → `test_next`) before body relay | multi-server scope; invisible in the single-server demo | [session 17](PROGRESS.md) |
| 2026-12-29 | proxy_pass variables template without `?`: the original request args are passed through; nginx's variables branch drops the original args unconditionally | existing test `proxy_pass_variable_uri_args_passthrough` encodes the current behavior — needs a semantics decision | [session 17](PROGRESS.md) |
| 2026-12-29 | Multi-server cached-error retry: anginx's budget allows N+1 attempts vs nginx's N (the round-robin tried mask gives each peer at most one try per request; anginx retry selection has no tried mask) | multi-server scope; invisible in the single-server demo | [session 17](PROGRESS.md) |
| 2026-12-29 | user-guide §8 deviations table (EN + ZH) claims "no priority_limit throttling" / "无 priority_limit 限速", but the priority_limit DoS throttle **is** implemented — §7 body text, code (`priority_budget` init/decrement/replenish mirroring ngx_http_v2.c:250/1990/3099) and test `priority_limit_dos_throttle` all confirm it | doc-accuracy bug surfaced while organizing ROADMAP/ISSUES; user-guide is outside this pass's two named docs — fix queued for confirmation | [session 18](PROGRESS.md) |

## Fixed

| Date | Issue | Landed | Detail |
|------|-------|--------|--------|
| 2026-12-29 | `example/deploy.sh` relative paths — certs / demo large file written outside `example/` (resolved against the repo-root CWD); `set -e` aborted silently (stderr swallowed by `2>/dev/null`) | branch `fix/example-demo-issues` (session 17) | [session 17](PROGRESS.md) |
| 2026-12-29 | proxy_pass variable-URI templates appended the location tail after the evaluated URI (`/var-uri/x` → `tag=demox`); nginx uses the evaluated URI verbatim (variables branch of `ngx_http_proxy_create_request`) | branch `fix/example-demo-issues` (session 17) | [session 17](PROGRESS.md) |
| 2026-12-29 | upstream retry cached-connection bump applied to every retry class — a single-server group retried read timeouts (2 backend hits for one client request); nginx gates the bump on `FT_ERROR` only | branch `fix/example-demo-issues` (session 17) | [session 17](PROGRESS.md) |
| 2026-12-29 | ROADMAP internal contradiction on h2 PRIORITY: task-pool P2 #15 labeled "bandwidth allocation + priority_limit" landed while the long-term backlog said "priority-tree bandwidth allocation remains" — clarified against vendor: priority_limit + waiting-queue weight ordering landed; nginx orders output-frame AND waiting queues by rank/rel_weight, full concurrent-frame weight scheduling not replicated under the serialized h2 proxy architecture | branch `fix/issues-roadmap-followup` (session 18) | [session 18](PROGRESS.md) |
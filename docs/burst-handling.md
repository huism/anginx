# Burst-traffic handling plan

> 🌐 **English** (default) | [中文](burst-handling.zh.md)

> **Status**: drafted 2026-12-29 (session 23); implementation queued
> per user decision — development starts on a dedicated branch after
> confirmation. All claims verified against `vendor/nginx-1.27.4`
> (byte-identical to the official tarball) and the local kernel uapi
> headers; supersedes the erroneous premises of an external reference
> note analyzed the same day (§1).

## 1. Background & verified basis

Trigger question: io_uring rings have fixed SQ/CQ depth — what happens
under a sudden burst of requests, how does nginx handle it, and does
nginx have this problem?

Verified facts (source citations in parentheses):

- **nginx 1.27.4 has no io_uring support at all**: zero `io_uring` /
  `ioring` grep hits across `src/`; event modules are epoll / kqueue /
  poll / devpoll / eventport / select / iocp / win32. (The reference
  note's "nginx io_uring since 1.21+" claim is fabricated.)
- nginx's only fixed-depth I/O queue is the **libaio** context:
  `io_setup(worker_aio_requests, ...)`, default 32
  (`ngx_epoll_module.c:168-172`, `:278`). Full-queue behavior degrades
  that request to a synchronous read — `ngx_linux_aio_read.c:121-123`
  (`EAGAIN` → `ngx_read_file`).
- io_uring semantics: SQ slot release is tied to **submission**
  (`io_uring_enter` copies the SQEs into the kernel's internal
  submission queue), not to completion reaping. CQ overflow parks CQEs
  on a kernel-side overflow list and raises `IORING_SQ_CQ_OVERFLOW`
  (uapi `io_uring.h:460`); there is no `-EBUSY` path for queue
  exhaustion.
- nginx burst layers: the epoll ready list is unbounded kernel state
  (`epoll_events` default **512** caps the per-wait batch —
  `ngx_epoll_module.c:1047`; the remainder stays ready); connections
  register EPOLLET + `NGX_USE_GREEDY_EVENT` (a short read keeps
  `rev->ready` set until a real EAGAIN — `ngx_recv.c:174`); the
  posted-events queue is unbounded; `NGX_LISTEN_BACKLOG` **511**
  (`ngx_linux_config.h:111`) overflow → SYN drop → client retransmit;
  `worker_connections` cap → accept then close; EPOLLEXCLUSIVE /
  reuseport spread the accept load.

Corrected misconceptions (do not reintroduce):

1. "Wait for CQEs before resubmitting" — wrong: submission itself
   frees SQ slots; waiting for completions serializes submit/dispatch
   and destroys throughput.
2. "Queue exhaustion returns `-EBUSY`" — no basis; the real failure
   modes are `-ENOMEM` on allocation and the overflow-list + flag
   handling for CQ.
3. "nginx pauses submission / reaps CQs under SQ pressure" — fiction;
   nginx has no SQ/CQ at all.
4. "nginx stops calling `accept()` under queue pressure" — wrong;
   nginx accepts until EAGAIN and lets the pool cap and the TCP
   backlog handle degradation.

## 2. Design principles

1. **SQ relief via submit, not via waiting for completions** — push
   self-recovery already implements this
   (`crates/ngx-event/src/ring.rs:76-85`).
2. **Never panic under ring pressure** — the master respawns only
   cleanly-exited workers (`crates/ngx-main/src/master.rs:49-55`);
   panic = non-clean exit = no respawn = permanent capacity loss.
   Correct behavior: nginx-style graceful degradation or clean exit.
3. **Invariant SQ ≤ CQ** — a single-pass submission burst is bounded
   by the SQ depth (2048) < CQ (4096, crate default 2×), and every
   wake reaps all CQEs (`http_server.rs:1797-1808`, `poll(1)`) → CQ
   overflow is structurally excluded at the current depths.
4. **Layered fallback, isomorphic with nginx** — ring (application
   backpressure) → TCP backlog 511 (kernel layer; overflow → SYN
   retransmit, self-healing) → worker_connections (application layer;
   over-limit accept → close + warning).
5. **Minimize per-request ring churn** — burst-time ring traffic =
   network I/O + accept re-arms + per-request `Timeout` SQEs (the
   largest churn source today; see P1).

## 3. Verified current state

| Mechanism | anginx today | nginx counterpart |
|---|---|---|
| SQ depth + full-queue self-recovery | 2048 + submit-retry (`ring.rs:39`, `:76-85`); c=1000 verified 20000/20000 (commit `0ab9c36`) | epoll ready list unbounded (problem class absent) |
| Reaping discipline | `poll(1)` reaps all CQEs; two-phase poll→dispatch (`http_server.rs:1797-1808`) | `epoll_events` 512/batch (`ngx_epoll_module.c:1047`) |
| Connection pool cap | 1024 enforced: over-limit accept→close + stderr warning (`master_e2e.rs:907-940`) | `worker_connections` → ngx_get_connection cap |
| Listen backlog | 511 mirrored (`listener.rs:29` `NGX_LISTEN_BACKLOG`) | `NGX_LISTEN_BACKLOG` 511 → retransmit self-heal |
| accept model | single-shot chained + workers share one listen fd, kernel io_uring wakeups distribute naturally (`master.rs:44-45`); `reuseport` directive landed (SO_REUSEPORT set on the shared socket via `Listener::bind_reuseport`) | EPOLLEXCLUSIVE / per-worker reuseport |
| Heartbeat infrastructure | 100ms MULTISHOT single SQE, kernel auto-rearms (`http_server.rs:114`, `:1891-1897`); DNS-result heartbeat-polling precedent (`:1412-1413`) | O(1) timer wheel |
| Graceful stop | WINCH noaccept | same |

## 4. Plan items

### P0 — unified push-failure policy (≈ half day; removes the last crash/stall paths)

`push` returns false only when `submit` fails — i.e. the ring is
globally unusable (a transient full queue is already absorbed by the
self-recovery). The current policy is inconsistent:

- two assert sites panic: `register_accept`
  (`http_server.rs:1885-1888`), file read (`:3681`) → panic =
  non-clean exit = the master does **not** respawn;
- the other ~16 sites discard the return value silently (`:1896` et
  al.) → a dropped SQE stalls that connection forever (exactly the
  worst outcome the `push` doc comment warns about).

**Change**: a server-level `push_sqe()` wrapper — false → CRIT log +
fatal flag → the dispatch loop returns `Err` at the next event
boundary → `run()` exits cleanly → **the master respawns the worker
via the clean-exit path** (`master.rs:49-55`). In-flight requests die
with the worker; the client sees RST and its retry lands on the new
worker — equivalent to an nginx worker crash-restart, without the
permanent loss. Replace all ~18 call sites; delete the two asserts.

**Acceptance**: fault-injection test (unusable ring → `push_sqe`
returns `Err` → worker clean exit → master respawn → service
recovers); c=1000 re-run without regression.

### P1 — timeout-SQE elimination via heartbeat deadlines (≈ 1–2 days; the largest burst-time ring-churn source) — **LANDED (session 24, branch `perf/timeout-sqe-heartbeat`)**

> **Landed shape (slightly different from the draft below, same
> semantics)**: instead of deadline *fields* on the connection /
> request structures, a server-level `DeadlineTable` (HashMap
> cookie → (Instant, kind)) holds at most one entry per live task —
> armed at every operation registration (cf. ngx_add_timer replacement
> semantics), purged via the new `remove_task` wrapper at task removal
> (cf. ngx_del_timer), swept on the bulk idle-close path, and fired by
> the existing 100ms heartbeat with state/kind validation against the
> live task. The table stays bounded by *live* tasks (not request
> rate), which the field-based draft would not guarantee on its own
> (stale fields would need the same removal hooks). The keepalive
> re-arm, the proxy phase registrations and the h2 stream phases all
> migrated; `KA_TIMEOUT_BIT`, the `ka_ts` / `timeout_ts` timespec
> fields and both `push_*_timeout` unsafe SQE arms are gone.
> Acceptance status: timeout-behavior tests all pass (workspace
> 664 → 668); the B-class RSS / bench-regression items ride the
> queued B/D micro-optimization session's A/B protocol.

ISSUES open entry #1 (its deferred scope is exactly this item): every
keep-alive re-arm and every proxy phase pushes a **never-cancelled**
`Timeout` SQE → under sustained bursts ① the SQ ring's burst buffer
is squeezed ② kernel timer objects accumulate with request rate ×
timeout window (ISSUES record: B-class 70k RPS accumulates hundreds
of thousands pending within a run) ③ expiries cause late CQE bursts
that jitter dispatch.

**Change** (the ISSUES deferred scope as recorded): keepalive-idle /
proxy-phase timeouts become **deadline fields** on the connection /
request structures, compared and fired by the existing 100ms
heartbeat scan (`http_server.rs:1412-1413` already uses the same
"heartbeat polling, latency ≤ 100ms" pattern for DNS results, with a
deviation note); the scan is O(n) but n is already scanned. ±100ms
precision is immaterial for second-granularity timeout directives
(keepalive_timeout / prox*_timeout). Remove the per-request
`one_shot` Timeout pushes (keep-alive re-arm `:2098` / `:4778` et al.
+ proxy phase registrations). nginx counterpart: timer-wheel
`ngx_add_timer` / `ngx_del_timer` replacement semantics.

**Payoff**: per-request ring churn drops sharply → effective burst
headroom doubles at the same depth; kernel memory stops growing; late
CQE bursts disappear.

**Acceptance**: existing timeout-behavior tests all pass; B-class
long run shows stable worker RSS; benchmarks without regression.

### P2 — reuseport per-worker accept spreading (optional enhancement, for a c≥2000 target)

Current state: `listen ... reuseport` is landed at the directive
level — the flag is parsed (`builtin.rs:163-165`) and
`Listener::bind_reuseport` sets SO_REUSEPORT on the master's shared
listen socket (`master.rs` `init_listeners`; tested at
`listener.rs:302`). Workers nevertheless share one fd; distribution
relies on kernel io_uring wakeups (`master.rs:44-45`; verified usable
at c=1000). Per-worker listen sockets (nginx-style: each worker binds
its own SO_REUSEPORT socket → independent accept queues, kernel
4-tuple hashing) are a **documented deviation** (user-guide `listen`
row: "per-worker socket cloning is unnecessary") — the deviation
holds at the current scale.

**Change** (re-evaluate the deviation, not fill a gap): if the burst
target reaches c≥2000 or measured distribution imbalance appears,
workers bind their own sockets after fork (`socket` +
`SO_REUSEPORT` + `bind` + `listen`, replacing the shared fd); the
master keeps the original socket for reload comparison (the
`listen_reuseport` field is already reserved for this).

**Acceptance**: c=2000 burst (4 workers × 1024 = 4096 capacity): even
per-worker connection distribution, over-limit connections gracefully
rejected (EOF/RST), ab failure count = rejection count, no hangs, no
panics.

### P3 — defensive & parity items (low priority, opportunistic)

- **CQ-overflow flag check**: structurally impossible at the current
  depths; document the invariant (SQ ≤ CQ) in the `ring.rs` comment.
  If depths ever become configurable: check `IORING_SQ_CQ_OVERFLOW`
  after `submit_and_wait` and reap before submitting; keep CQ ≥ 2×SQ.
- ~~**Stale `listener.rs:6-7` comment sync**~~ **done (session 24,
  folded into `perf/timeout-sqe-heartbeat` per the ISSUES note)**:
  the module header now documents `SO_REUSEPORT` via
  `Listener::bind_reuseport`.
- **limit_req / limit_conn absence**: a feature-parity gap (nginx's
  503 shaping), **not a burst-correctness item** — backlog retransmit
  + pool rejection already cover extreme-overload degradation; a
  separate milestone if parity is wanted.
- **Configurable ring depth**: won't do. 2048 is verified to cover
  the worst burst (`ring.rs:33-38` comment records the rationale).

## 5. Explicit non-goals (correcting the reference note)

1. ✗ **Waiting for CQEs before submitting** — mechanism error:
   submission frees the slots; waiting for completions serializes
   submit/dispatch and destroys throughput.
2. ✗ **Blindly enlarging the depth** — 2048 is verified sufficient;
   excess only adds mmap memory and cache pressure without throughput
   gain (queueing theory: past saturation, latency rises, throughput
   is flat).
3. ✗ **"Pausing accept" based on queue pressure** — nginx does not do
   this either; accept until EAGAIN and let the pool cap reject and
   the backlog degrade.
4. ✗ **Panicking on push failure** — the master does not respawn
   non-clean exits → permanent capacity loss; correct = clean exit +
   master respawn (P0).

## 6. Verification plan

1. c=1000 bench re-run (baseline 20000/20000, commit `0ab9c36`);
2. new c=2000 burst scenario: graceful rejection (EOF/RST) + workers
   alive + failure count = rejection count (no hangs);
3. fault injection: broken ring → clean exit → master respawn →
   service recovers;
4. B-class 70k RPS long run: worker RSS before/after P1; late-CQE
   burst spikes gone;
5. `bench-m9.sh` full regression: A 102 / B 90 / C 101 / F 99 / G 98
   / D 94 % must not decrease.

## 7. Implementation order & queue status

**P0 (≈ half day) → P1 (≈ 1–2 days) → P2 (≈ 1 day, only if c≥2000 is
a target) → P3 (opportunistic)**. Per user decision (2026-12-29): the
plan is documented now, **development deferred** — it starts later on
a new branch after confirmation (branch discipline). P1 corresponds
to the ISSUES open entry #1 (timeout-SQE accumulation); P2
corresponds to re-evaluating the documented reuseport deviation in
the user-guide.

**Status update (session 24)**: the user directed the ISSUES-ledger
items first — **P1 landed** on `perf/timeout-sqe-heartbeat` (ahead of
P0 in the drafted order; it is a self-contained ledger fix). The
P3 listener-comment item landed folded into the same branch. P0 /
P2 / remaining P3 stay queued per the original deferral.
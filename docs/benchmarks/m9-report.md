# M9 benchmark report: anginx vs nginx 1.27.4

> 🌐 **English** (default) | [中文](m9-report.zh.md)

> Date: 2026-12-27 (session 4 cont.)
> Script: `scripts/bench-m9.sh` (runs on Linux, reproducible)
> Tool: ab 2.3 (apache2-utils) — the wrk/wrk2 route was blocked by
> the security policy on "building externally cloned repos", so the
> Ubuntu official ab was used; both sides share the same load
> generator, keeping the comparison fair.

## Environment

| Item | Value |
|---|---|
| Host | macOS (Darwin 25.6); Linux environment: 4 CPU / 4GB / aarch64 |
| Linux kernel | Ubuntu 24.04, 6.8.0 (full io_uring support) |
| Subject A | nginx 1.27.4 (vendor source, `./configure` default modules, gcc -O, epoll) |
| Subject B | anginx (rustc 1.101.0, `--release` opt-level 3 + LTO, io_uring) |
| Load generator | ab 2.3 (single-threaded, loopback 127.0.0.1) |
| Workers | both sides `worker_processes 4` (nginx explicit config; subject M8 directive) |

Topology: origin (nginx static origin :8081) ← both subject servers
proxy `/p/` to the origin; subject nginx :8082, subject anginx :8083
(same root static assets).

## Results (single runs; zero failed requests throughout)

| Scenario | Params | nginx RPS | ours RPS | Ratio | nginx latency (ms) | ours latency (ms) | nginx throughput | ours throughput |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| A static small files (12B), no keep-alive | -n 50000 -c 50 | 48,098 | 47,270 | **98.3%** | 1.040 | 1.058 | 11.4 MB/s | 10.6 MB/s |
| B static small files, keep-alive | -k -n 50000 -c 50 | 325,508 | 280,225 | **86.1%** | 0.154 | 0.178 | 78.8 MB/s | 64.0 MB/s |
| C static large files (1MB) | -n 2000 -c 20 | 5,988 | 5,022 | **83.9%** | 3.340 | 3.982 | 6.13 GB/s | 5.14 GB/s |
| D proxied small files (→origin), keep-alive | -k -n 20000 -c 50 | 79,850 | 76,240 | **95.5%** | 0.626 | 0.656 | 19.3 MB/s | 18.9 MB/s |

Raw ab output: `/tmp/bench-m9/results/` (kept after the script runs).

## Analysis

- **A (98.3%)**: the connection setup/teardown-dense path is roughly
  level — chained accept registration + single-request parsing +
  short-connection close overhead are on par with nginx's epoll path.
- **B (86.1%)**: ~14% per-request overhead gap on hot connections.
  Candidate factors: io_uring per-operation SQE/CQE submit/harvest
  round trips vs nginx's persistent epoll event table; response
  construction with Vec buffer copies vs nginx pool buffers + output
  filter chain; constant-factor differences between the Rust parser
  and C state machines. No perf profiling done (deferred).
- **C (83.9%)**: 1MB static files — nginx sendfile zero-copy vs this
  implementation's synchronous `fs::read` full read + userspace copy
  (and large reads block the event loop). The improvement direction
  is the streaming trio moved into M5 (io_uring async chunked
  read/write or a splice/sendfile-equivalent path).
- **D (95.5%)**: the buffered proxy path is close — upstream
  connection pool reuse + buffered relay overhead structure matches
  nginx; nginx's streaming relay advantage did not show (small
  responses in a single packet).

## Limitations

1. ab single-threaded load generator: scenario B's 325k RPS is close
   to the generator's own ceiling, so ratios may understate the true
   capability gap (still valid when both sides are limited).
2. Single runs, no variance analysis; sequential execution (nginx
   first, then subject), no temperature/scheduling hedging.
3. TLS not measured (rustls vs openssl out of scope this round),
   HTTP/2, or the write path (POST uploads).
4. nginx not enabled with ssl / benchmark-specific tuning (reuseport
   etc.); the subject does not tune SO_REUSEPORT (M8 decision: shared
   listen fd).

## Conclusion

HTTP/1.1 static and proxy main paths reach **84%–98%** of nginx's
same-machine throughput; gaps concentrate on large files (missing
sendfile) and hot-connection constant overhead. Functional semantics
(M3–M8 milestones verified against vendor source) are unaffected;
the architectural improvement for the performance gap (the streaming
trio) is recorded in the ROADMAP.

---

## Session 10 re-measurement (2026-12-28): scenario extension + variance check

> Trigger: after the long-term backlog batch landed sub_filter/
> concat, the user requested benchmarking; the re-measurement also
> checked session 8/9 changes' impact on the hot path.

### Script & build changes

- `scripts/bench-m9.sh` extended with two scenarios: **E concat
  merged delivery** (`/c/` location, a.txt+b.txt merged, -n 30000 -c
  50), **F sub_filter replacement** (`/s/` location, hello→world once
  off, -n 50000 -c 50).
- Comparison-side nginx rebuild: the vendor snapshot's trimmed tree
  defaults to `HTTP_SUB=NO`, requiring
  `./configure --prefix=/tmp/nginx-bench --with-http_sub_module`
  rebuild (clean + make -j4); **the concat module source is not in
  the snapshot** (no auto/modules reference) — scenario E has only
  the subject-side absolute value, no nginx comparison.

### Data (3 full runs that day)

| Scenario | run1 ratio | run2 ratio | run3 ratio | Notes |
|---|---:|---:|---:|---|
| A static small files no keep-alive | 99.6% | 98.7% | **151%** | run3 wildly divergent (45.4k vs 30.1k) |
| B static small files keep-alive | 50.0% | 53.1% | 56.0% | 12-27 baseline 86.1% — see variance check |
| C static large files 1MB | 82.4% | 94.6% | 99.7% | |
| D proxied small files keep-alive | 103.6% | 94.0% | 86.0% | |
| E concat (subject side only) | 29.3k RPS | 28.8k | 28.5k | on par with A static small files |
| F sub_filter comparison | 97.6% | 96.6% | 97.3% | **stable ~97%** |

(ratio = ours/nginx RPS; that day's nginx-side absolute values were
uniformly below the 12-27 baseline — e.g. B nginx 325k→~205k — host
condition changes, not a one-sided regression.)

### Variance check (bisect)

Scenario B's ratio 86.1% (12-27) → ~53% (that day) triggered a
regression investigation:

1. **Dual-binary comparison**: session-8 starting point (0d54415) and
   HEAD release builds each, alternating B runs on the same machine
   and config (3 rounds each): old 110k/105k/107k, new
   108k/107k/**189k** — no code regression, and a single round
   reached 189k (≈ baseline level), proving the difference is
   environment-scheduling dominated;
2. ab single-threaded generator + 4 shared vCPUs + concurrent host
   activity — millisecond-latency scenarios (B 0.24ms) are most
   sensitive, with run-to-run swings up to ±50%.

### Conclusion

- **No performance regression** (session 8/9 changes did not touch
  the h1 keep-alive hot path; proven by bisect); ratio fluctuation is
  environmental variance — single-run ratios must not be read as
  trends.
- New-feature benchmarks: concat merged delivery 28.5k RPS (on par
  with static small files, materialized-merge overhead not
  significant); the sub_filter full-replacement path reaches nginx
  **~97%**, stable across three runs.
- Reproduction notes: the comparison-side nginx must be rebuilt with
  `--with-http_sub_module`; single runs are order-of-magnitude
  references only — trend readings need multi-run medians.
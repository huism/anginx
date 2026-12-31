# anginx vs nginx visual benchmark (example/bench)

> 🌐 **English** (default) | [中文](README.zh.md)

A self-contained benchmark dashboard component: tune load-test
parameters in the browser, watch the run live, and compare anginx
against nginx with graphical results (RPS / latency / ratio chips /
detail table with hover tooltips). Methodology mirrors
`scripts/bench-m9.sh` (substantial warmup, CPU pinning, sanity retry,
inter-measurement cooldown, multi-round median + CV%). Python stdlib
only — no dependencies, no CDN.

## Quick start

Prerequisites:

- **Linux** (io_uring) + release build: `cargo build --release`
  (`target/release/anginx`)
- nginx 1.27.4 binary for the comparison side (optional):
  `vendor/nginx-1.27.4/objs/nginx` (via `scripts/fetch-nginx.sh`;
  without it the component degrades to anginx-only absolute values)
- ab (apache2-utils) on PATH, or `AB=/path/to/ab` — root-less deb
  extractions work via `LD_LIBRARY_PATH` (auto-detected under
  `/tmp/ab-local`)
- taskset optional (CPU pinning; skipped with a note when unavailable
  or <8 CPUs)

```bash
python3 example/bench/serve.py          # dashboard: http://127.0.0.1:18090/bench/
python3 example/bench/serve.py 19090    # custom port
```

Open the printed URL, pick scenarios, tune parameters, hit
**开始压测**. The progress panel shows the live phase/step; charts and
the table render progressively as rounds complete. A run in progress can
be cancelled at any moment with **中止压测** (`POST /api/abort` — the
ab subprocess is killed promptly, partial results are kept, the phase
turns `aborted`). Ctrl-C (or SIGTERM) stops everything — subject
servers are cleaned up automatically.

## Integration with the demo site

`example/deploy.sh` starts the control plane alongside the demo backend
(best-effort — a failed start only warns). The demo site (anginx
:18080) then serves the dashboard itself: `www/bench/` is static
content under the demo root, and the API is proxied with prefix
replacement (`location /bench/api/` → `http://127.0.0.1:18090/api/`,
cf. the `/v1/` demo):

- embedded: **http://127.0.0.1:18080/bench/**
- standalone: **http://127.0.0.1:18090/bench/** (control plane serves
  both the page and the API)

All API calls in the dashboard JS are relative (`api/…` resolved
against the page URL `/bench/…`), so the same page works on both
mounts with no injection. `example/stop.sh` stops the control plane
(and any bench subject servers it still runs).

## Parameters

| Control | Meaning | Default |
|---|---|---|
| 场景 | static small (no keep-alive) / static small (keep-alive) / static large 1 MiB / proxied small (via origin) | first two |
| 并发 `-c` | ab concurrency | 50 |
| 请求数 `-n` | requests per measured run | 20000 |
| 轮数 | measured rounds — median + CV% over rounds | 1 |
| 预热 | substantial warmup load before round 1 | on |
| CPU 钉核 | taskset pinning (auto-plan: server 0-3 / origin 4-7 / ab 8-11) | on |

Parameters persist across page reloads (localStorage).

## Architecture

- **Control plane**: `serve.py` — Python stdlib `ThreadingHTTPServer`
  on 127.0.0.1:18090; serves the dashboard (`www/`), the run API, and
  orchestrates the engine (background thread, one run at a time).
- **Subjects** (generated configs + test assets under `run/`,
  gitignored): nginx-test `:18091`, anginx-test `:18092` (both
  `worker_processes 4`, same static root); static origin `:18093`
  (nginx) backs the proxy scenario. Both subjects are started with
  the same pinning plan; the load generator gets its own set.
- **Load generator**: ab — the same binary drives both sides (fair
  comparison; the CLI harness additionally supports `GEN=wrk`
  keep-alive-native cross-validation from the distro official wrk
  package — the dashboard stays on ab, cf. `scripts/bench-m9.sh`).
- **Results**: live partial medians while running; final medians +
  ratios + per-round samples persisted to `run/results.json`
  (restored on page reload / server restart).

## Methodology notes

- Mirrors `scripts/bench-m9.sh`: warmup, inter-measurement cooldown,
  sanity retry on malformed rounds (WSL2 clock resync can produce
  negative ab metrics), multi-round median + CV% drift metric.
- **Short runs are noisy**: demo-scale request counts (e.g. `-n 3000`)
  are dominated by connection-setup transients — ratios can swing
  ±10pp between runs. For stable readings raise `-n` (100000+) and
  rounds (≥3), cf. the reproducibility section of the benchmark
  report (`docs/benchmarks/m9-report.md`, session-22 section).
- Pinning matters for cross-machine stability (the auto-plan needs
  ≥8 CPUs; below that it is skipped with a note).

## API (for scripting)

| Endpoint | Purpose |
|---|---|
| `GET /api/status` | binary availability, pinning plan, busy flag, scenario list |
| `POST /api/run` | start a run `{scenarios, concurrency, requests, rounds, warmup, pin}` (409 while busy) |
| `GET /api/progress` | live phase / step / elapsed |
| `GET /api/results` | last or in-progress results (rounds, medians, ratios, notes) |
| `POST /api/stop` | stop the subject servers (results kept) |
| `POST /api/abort` | cancel the in-progress run (kills the ab subprocess, keeps partial results) |

## Cleanup

Ctrl-C (or SIGTERM) terminates the subject servers; the
**停止被测服务器** button does the same without exiting the control
plane. All runtime artifacts live under `run/` (gitignored):
generated configs, test assets (hello.txt / big.bin), pid/log files,
`results.json`.
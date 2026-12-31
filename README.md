# anginx

> 🌐 **English** (default) | [中文](README.zh.md)

An asynchronous web server that reimplements the full nginx feature set
using **Rust + io_uring**.

> **Current status**: all development milestones and the long-term
> backlog are complete (module plug-in architecture / streaming pipeline /
> h2c proxy_pass / USR2 upgrade chain / FastCGI module, etc.); all 746
> tests pass on Linux. See [docs/PROGRESS.md](docs/PROGRESS.md) and
> [docs/user-guide.md](docs/user-guide.md) §8 for progress and
> deviations.

## Project goals

With nginx as the feature blueprint (reference source: nginx 1.27.4,
in `vendor/`, fetched via `scripts/fetch-nginx.sh`), implement a
high-performance, event-driven HTTP server on Linux io_uring in Rust,
reproducing nginx's core capabilities step by step:

- Configuration system (nginx-style config file parsing)
- Event-driven network layer (io_uring: fully async
  accept/read/write/timeout)
- Full HTTP/1.1 semantics (keepalive, chunked, pipelining)
- Static file serving, virtual hosts, location matching
- Logging (access log / error log)
- Reverse proxy and upstream load balancing
- TLS (HTTPS)
- HTTP/2
- master/worker multi-process model with signal control
  (reload / reopen / quit / USR2 binary upgrade / WINCH noaccept)

## Platform note

io_uring is a **Linux-only** kernel feature (kernel ≥ 5.10 required,
≥ 6.x recommended). **All scripts/tests/benchmarks run directly on
Linux** (native cargo, no middleware layer) — see
`docs/development.md`.

## Layout

```
ioring_nginx/
├── Cargo.toml          # cargo workspace
├── LICENSE             # MIT license
├── CONTRIBUTING.md     # contribution guide (English default; 中文: CONTRIBUTING.zh.md)
├── CLAUDE.md           # development guide & session entry point (Chinese only, by design)
├── docs/
│   ├── ROADMAP.md      # development roadmap (milestones & candidate tasks)
│   ├── PROGRESS.md     # development progress log (updated after each session)
│   ├── architecture.md # architecture design (mapped against nginx source layout)
│   ├── development.md  # dev environment, test system, daily workflow
│   ├── user-guide.md   # user manual (directive reference / ops / deviation table)
│   ├── examples.md     # feature examples (config + verification commands)
│   ├── modules.md      # module system (authoring / assembly / add-remove / nginx mapping)
│   └── benchmarks/     # benchmark reports (ab vs nginx 1.27.4)
├── crates/
│   ├── ngx-core/       # foundation: buffer, chain, lists, logging, utilities
│   ├── ngx-event/      # event layer: io_uring event loop, timers, signals
│   ├── ngx-conf/       # config parsing (nginx config file syntax)
│   ├── ngx-http/       # HTTP protocol layer: parsing, responses, modules
│   └── ngx-main/       # main program: master/worker process model
├── example/            # demo site: static site + API + one-shot deploy/test scripts
│   ├── deploy.sh       # one-shot deploy (build → start → self-check)
│   ├── test.sh         # feature test suite (53 assertions)
│   └── README.md       # feature map & usage guide
├── scripts/
│   ├── fetch-nginx.sh  # download the nginx reference source into vendor/
│   ├── ci.sh           # local CI pipeline (fetch/fmt∥/test/clippy/release/package∥smoke)
│   └── bench-m9.sh     # benchmark (ab vs nginx, runs directly on Linux)
├── logs/               # runtime artifacts (pid/logs from the default config; gitignored)
├── html/               # runtime artifact (default-config static root; gitignored)
└── vendor/             # nginx reference source (gitignored)
```

## Quick start

```bash
# Build and test directly on Linux (Rust toolchain required, see docs/development.md)
cargo build --workspace
cargo test --workspace

# or run the local CI pipeline
scripts/ci.sh
```

## Documentation

Every document has an English (default) and a Chinese (`.zh.md`)
version (`CLAUDE.md` is the exception — Chinese only, by design):

- [Roadmap](docs/ROADMAP.md) · [中文](docs/ROADMAP.zh.md)
- [Progress](docs/PROGRESS.md) · [中文](docs/PROGRESS.zh.md)
- [Architecture](docs/architecture.md) · [中文](docs/architecture.zh.md)
- [Development environment & test system](docs/development.md) · [中文](docs/development.zh.md)
- [User guide](docs/user-guide.md) (directive reference / ops / known deviations) · [中文](docs/user-guide.zh.md)
- [Feature examples](docs/examples.md) (config samples + verification commands) · [中文](docs/examples.zh.md)
- [Demo site](example/README.md) (one-shot deployable site + API + feature tests) · [中文](example/README.zh.md)
- [Module system](docs/modules.md) (plug-in assembly: authoring / add-remove / nginx mapping) · [中文](docs/modules.zh.md)
- [Contributing guide](CONTRIBUTING.md) · [中文](CONTRIBUTING.zh.md)
- [License](LICENSE) (MIT)

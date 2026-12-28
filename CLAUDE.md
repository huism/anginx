# CLAUDE.md — anginx development guide

> 🌐 **English** (default) | [中文](CLAUDE.zh.md)

> **This file is the entry point for continuing development.** Before
> starting work in any new session, read this first, then
> `docs/PROGRESS.md`.

## Project in one sentence

Reimplement the full nginx feature set with Rust + io_uring (Linux),
building an asynchronous nginx.

## Key decisions (settled — do not relitigate)

| Decision | Outcome |
|---|---|
| Language | Rust (user-specified) |
| Async framework | Self-built event loop over io_uring syscalls (`io-uring` crate or raw syscall bindings); no tokio scheduler |
| Dev platform | **Runs directly on Linux** — all scripts/tests/benchmarks have no middleware (native cargo); local helpers for non-Linux hosts are not tracked in git (2026-12-28 user decision; Claude guidance for local environments lives in `CLAUDE.local.md`, untracked) |
| Reference source | nginx 1.27.4 (stable), in `vendor/nginx-1.27.4/`, gitignored, fetched via `scripts/fetch-nginx.sh` |
| CI | Local CI (`scripts/ci.sh`, five steps: build/test/clippy/fmt/release); GitHub Actions workflow prepared (`.github/workflows/ci.yml`, activates once a remote is configured) |

## Platform capability check (first step of development)

Before developing, run `uname -s` to determine the platform and pick
the matching workflow:

- **Linux**: everything runs natively and directly — build/test/
  benchmark/demo site all via plain cargo and shell. **No virtual
  machine concept exists or is needed** (this repo deliberately
  contains no VM-related content).
- **Non-Linux host** (e.g. macOS): only the pure-logic subset is
  testable in-repo (`cargo test -p ngx-core -p ngx-conf -p ngx-http
  -p ngx-main`); for the full build/test flow consult the local
  helper guide `CLAUDE.local.md` — that file **may not exist** (each
  host configures its own; untracked; a Linux machine has neither and
  should not have one). If it is absent, do not invent it: follow the
  in-repo Linux workflow and state the limitations.

## Current status at a glance

- Milestones: **M0–M9 all ✅ + long-term backlog complete** (sessions
  6/7/8: module plug-in architecture, streaming trio, h2c
  proxy_pass, USR2 upgrade chain, dead-connection retry, multipart
  range, h2 dual-layer flow control / scoped PRIORITY, etc.) — see
  `docs/ROADMAP.md`
- Test baseline: all 480 tests pass on Linux; coverage 92.34%
  (measured after session 10)
- Progress log: `docs/PROGRESS.md` (must be updated at the end of
  every session)
- Next steps: see the "next steps" section at the top of
  `docs/PROGRESS.md` (only external-dependency items remain: CI
  remote-ization, wrk benchmarks)

## Development conventions (mandatory)

1. **Git commits**: one commit per feature / bug fix / docs update.
   - Message format: `<type>: <summary>`, type ∈ {feat, fix, docs, refactor, test, build, chore}
   - End with `Co-Authored-By: Claude Code <noreply@anthropic.com>`
2. **Tests**: every feature must have complete tests.
   - Unit tests: `#[cfg(test)]` modules next to the source
   - Integration tests: `crates/*/tests/` or workspace-level `tests/`
   - All tests must pass on Linux; io_uring-dependent tests cannot
     run on non-Linux platforms
3. **Documentation**: keep docs in sync with development. Update
   `docs/architecture.md` when public APIs or architecture decisions
   change; update `docs/PROGRESS.md` at the end of every session.
4. **Code style**: `cargo fmt`; keep `cargo clippy` warning-free as
   much as possible.
5. **nginx contrast**: when reproducing an nginx module/behavior,
   note the corresponding nginx source file in code comments in the
   repo's established form (e.g.
   `// 对照: nginx src/http/ngx_http_request.c ngx_http_process_request_line`;
   English docs use the equivalent "Mirrors nginx ..." wording).

## Build and test (runs directly on Linux)

```bash
cargo build --workspace           # build
cargo test --workspace            # full test suite
scripts/ci.sh                     # one-shot local CI (build/test/clippy/fmt/release)
bash scripts/bench-m9.sh          # benchmark
```

## Directory & module mapping (against nginx source)

| This project's crate | Corresponding nginx source | Responsibilities |
|---|---|---|
| `crates/ngx-core` | `src/core/`, `src/os/` | memory/buffers (ngx_buf_t), lists, logging, atomics, utilities |
| `crates/ngx-event` | `src/event/`, `src/os/unix/` | event loop (epoll→io_uring), timers, signals, connection abstraction |
| `crates/ngx-conf` | `src/core/ngx_conf_file.c` etc. | config file lexing/parsing, directive registration |
| `crates/ngx-http` | `src/http/`, `src/http/modules/` | HTTP parsing, request handling, feature modules |
| `crates/ngx-main` | `src/core/nginx.c` | main, master/worker process model, signal handling |

## Continuing-development prompts

The user will say "continue development" or similar. Then:

1. Read `docs/PROGRESS.md` to find the "next steps"
2. Read `docs/ROADMAP.md` to confirm unfinished tasks of the current
   milestone
3. Proceed in milestone order; commit and update PROGRESS.md as each
   feature lands
4. For nginx behavior details, consult the corresponding source in
   `vendor/nginx-1.27.4/` to confirm semantics
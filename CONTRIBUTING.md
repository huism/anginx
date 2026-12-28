# Contributing to anginx

> 🌐 **English** (default) | [中文](CONTRIBUTING.zh.md)

Thanks for your interest in contributing! anginx is a Rust + io_uring
reimplementation of nginx's full feature set; contributions of all
kinds are welcome — features, bug fixes, tests, benchmarks, and
documentation.

> **Note**: `CLAUDE.md` (the AI/developer session entry guide) is
> maintained in Chinese only, by design.

## License

By submitting a contribution you agree that it is licensed under the
[MIT License](LICENSE) — the license covering the whole repository.

## Getting set up

anginx requires **Linux** (io_uring; kernel ≥ 5.10, ≥ 6.x recommended)
and the Rust toolchain. See [`docs/development.md`](docs/development.md)
for the full environment preparation, daily workflow, and platform
limitations.

```bash
cargo build --workspace     # build
cargo test --workspace      # full test suite (must pass on Linux)
scripts/ci.sh               # one-shot local CI (build/test/clippy/fmt/release)
```

Before opening a pull request, make sure all of these pass with zero
warnings:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/ci.sh
```

## Contribution guidelines

1. **One concern per commit.** Each feature / bug fix / docs update
   gets its own commit. Commit message format: `<type>: <summary>`,
   where type ∈ {feat, fix, docs, refactor, test, build, chore}.
2. **Every feature needs complete tests.** Unit tests live in
   `#[cfg(test)]` modules next to the source; integration tests in
   `crates/*/tests/` or workspace-level `tests/`; parsing/protocol
   boundaries get fuzz coverage (see the testing section of
   [`docs/development.md`](docs/development.md)). All tests must pass
   on Linux.
3. **Document as you go.** Public API / architecture changes update
   [`docs/architecture.md`](docs/architecture.md); every session ends
   with a [`docs/PROGRESS.md`](docs/PROGRESS.md) update. Documentation
   is bilingual: English at the canonical path (default) and Chinese
   at `<name>.zh.md`; keep both versions and their links in sync.
4. **Code style.** `cargo fmt`; keep `cargo clippy` warning-free.
5. **nginx contrast.** When reproducing an nginx module or behavior,
   note the corresponding nginx source file in a code comment (e.g.
   `// 对照: nginx src/http/ngx_http_request.c ngx_http_process_request_line`).
   Deviations from nginx semantics belong in the deviation table of
   [`docs/user-guide.md`](docs/user-guide.md) §8.
6. **Reference source.** nginx 1.27.4 lives in `vendor/` (gitignored)
   — fetch it with `scripts/fetch-nginx.sh` to verify semantics
   against the real thing.

## Where to start

- [`docs/ROADMAP.md`](docs/ROADMAP.md) — milestones and the candidate
  development task pool (P0–P3 priorities)
- [`docs/PROGRESS.md`](docs/PROGRESS.md) — current status and next
  steps
- [`example/`](example/README.md) — the demo site with one-click
  deploy and a 53-assertion feature test suite
- [`docs/modules.md`](docs/modules.md) — the module system: writing,
  assembling, and removing modules

## Reporting issues

Please include: your Linux kernel version (`uname -r`), the
configuration used, the exact command/request, and the observed vs.
expected behavior. Benchmark-related reports are especially valuable
with multi-run medians — single runs swing ±50% on shared machines
(see [`docs/benchmarks/m9-report.md`](docs/benchmarks/m9-report.md)).
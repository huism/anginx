# Development environment

> 🌐 **English** (default) | [中文](development.zh.md)

> **Project convention: all scripts/tests/benchmarks run directly on
> Linux** (native cargo, no middleware layer). io_uring is a
> Linux-only kernel feature (≥ 5.10 required, ≥ 6.x recommended).

## Linux environment preparation

1. Kernel version: `uname -r` (≥ 5.10 required; ≥ 6.1 recommended for
   full io_uring features)
2. Build dependencies: `build-essential` (gcc/make, needed by the
   rustc linker)
3. Rust toolchain: rustup (stable, `x86_64-unknown-linux-gnu` or
   `aarch64-unknown-linux-gnu`)
4. Verify io_uring: `cargo test -p ngx-event` (the crate probes
   itself)

Optional (benchmarks / coverage):

```bash
sudo apt-get install apache2-utils        # ab (scripts/bench-m9.sh)
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked     # coverage
```

## Daily workflow

```bash
cargo build --workspace            # build
cargo test --workspace             # full test suite
cargo fmt --all                    # format
cargo clippy --workspace --all-targets -- -D warnings
cargo run -- -c conf/nginx.conf    # run

scripts/ci.sh                      # one-shot local CI (build/test/clippy/fmt/release)
bash scripts/bench-m9.sh           # benchmark (needs the nginx vendor build + ab)
```

## Commit and documentation rules

**Git discipline**:

- One commit per feature / bug fix / doc update; message format
  `<type>: <summary>`, type ∈ {feat, fix, docs, refactor, test,
  build, chore}, ending with
  `Co-Authored-By: Claude Code <noreply@anthropic.com>`
- **Never auto-push after a local commit** (user rule,
  2026-12-28): stop at the local commit; `git push` only after
  explicit user confirmation

**Documentation discipline** (two layers):

1. **Markdown docs** (`docs/*.md`, `README.md`, `CONTRIBUTING.md`):
   bilingual — English occupies the canonical path, Chinese lives
   in a sibling `<name>.zh.md` with cross-linking banners; any doc
   update syncs both versions **in the same commit**. Link
   discipline: English docs link English siblings only; Chinese
   docs link `.zh.md` targets (except banners). Exceptions:
   `CLAUDE.md` is Chinese-only by design; `CLAUDE.local.md` /
   `docs/development-local.md` are untracked and not bilingual.
2. **Rustdoc** (`///` and `//!` doc comments, user rule,
   2026-12-28): **English only**, and **no task-management
   language** — no task-pool numbers, session numbers, milestones,
   or "separate task"-style phrasing. Document only **functional
   behavior, caveats (deviations/limitations), and examples**;
   nginx source references (`mirrors ngx_xxx`) are functional and
   stay. Plain `//` code comments are exempt (the nginx-correspondence
   convention keeps Chinese). Watch for line-leading `+` / numbered
   list continuations (clippy `doc_lazy_continuation`). Self-check:
   `grep -rnP "^\s*(///|//!).*[一-鿿]" crates/` must be empty.

## Platform limitations (important)

- `ngx-event` depends on io_uring and is **compilable on Linux only**
  (the crate has a compile_error gate); it is listed as
  `[target.'cfg(target_os = "linux")'.dependencies]`, so `ngx-http` /
  `ngx-main` compile on non-Linux platforms (their io_uring/fork
  modules are skipped by `#[cfg(target_os = "linux")]` gates).
- On non-Linux platforms (e.g. macOS) a workspace-wide `cargo build`
  fails (the ngx-event gate) — expected behavior.
- On non-Linux platforms you can develop/test the platform-independent
  crates (pure logic + full fuzz coverage):
  ```bash
  cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main
  ```
- Full builds/tests (including ngx-event, io_uring/fork paths) must
  run on Linux.

## Test system

Three test layers + coverage measurement. **Convention: every feature
must have complete corresponding tests** (unit tests primary, e2e for
behavior paths, fuzz for parsing/protocol boundaries).

### 1. Unit tests (`#[cfg(test)]`, next to the source)

Pure logic (parsers/normalization/constructors/decision matrices) is
testable cross-platform; process/kernel interactions (fork, io_uring,
signalfd) are testable on Linux only (cfg gates).

### 2. Integration / e2e tests (`crates/*/tests/`)

- `ngx-main/tests/master_e2e.rs`: the master/worker process model
  (fork counts, signal semantics, reload/reopen, the USR2 upgrade
  chain, WINCH noaccept, respawn, pid file, daemon) — spawns the real
  binary
- `ngx-http` e2e (embedded in `http_server.rs`): real HTTP semantics
  (static/proxy/location/gzip/TLS/h2/pipelining, etc.)

### 3. Fuzz tests (`tests/fuzz*.rs`)

Implemented in stable Rust with **no libFuzzer/nightly dependency**:
xorshift64* deterministic PRNG + fixed seeds (panics on failure carry
the seed and input fragments for manual shrinking). Two assertion
classes:

- **No crashes**: parsers/codecs never panic on arbitrary input
  (structured errors are legitimate outcomes)
- **Invariants/properties**: monotonic line bounds, round-trip
  consistency (encode→decode, compress→decompress, chunked
  encode→decode), structural invariants (URI normalization
  fold/collapse), and semantic boundaries verified against the vendor
  source (e.g. the three HTTP/0.9 shapes, header trim is spaces only)

```bash
cargo test -p ngx-conf --test fuzz     # single fuzz crate
cargo test --workspace                 # everything (including all fuzz)
```

Real bugs found and fixed (fuzz value examples):
- ngx-conf recursive-descent stack overflow on deep nesting →
  `MAX_NESTING_DEPTH=512` guard
- ngx-http h2 frame R-bit check used the wrong byte bit (wrongly
  rejecting legal stream_id ≥ 0x80) → mask semantics fixed against
  the vendor `parse_sid`

### 4. Coverage (cargo-llvm-cov)

```bash
cargo llvm-cov --workspace                            # per-file coverage table
cargo llvm-cov --workspace --json --output-path /tmp/cov.json
# extract uncovered lines from JSON segments: execute_at ranges with count==0
```

**Current baseline** (2026-12-28, re-measured in session 10): all
**480 tests pass** on Linux; line coverage **92.34%** (TOTAL,
cargo-llvm-cov); lowest is ngx-main/master.rs at **81.56%** — the
remainder is non-injectable fork/kill/signal error branches. Other
uncovered code = OS error branches and defensive dead code, all
commented.

### Run cheatsheet

```bash
cargo test --workspace                           # everything (480)
cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main   # non-Linux subset
cargo test -p ngx-http --test fuzz_parsers --test fuzz_protocol   # single fuzz
scripts/ci.sh                                    # full local CI
```
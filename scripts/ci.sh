#!/bin/sh
# 本地 CI（对照 .github/workflows/ci.yml 的检查项）。
#
# 直接在 Linux 上运行（cargo 原生执行；GitHub Actions 同款检查：
# build/test/clippy/fmt/release 构建产物）。
#
# 用法: scripts/ci.sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "== [1/5] build =="
cargo build --workspace

echo "== [2/5] test =="
cargo test --workspace

echo "== [3/5] clippy (-D warnings) =="
cargo clippy --workspace --all-targets -- -D warnings

echo "== [4/5] fmt =="
cargo fmt --all -- --check

echo "== [5/5] release build (构建产物) =="
cargo build --release --workspace

echo "CI: all checks passed"
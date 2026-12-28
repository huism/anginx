#!/bin/sh
# 本地 CI（对照 .github/workflows/ci.yml 的检查项）。
#
# 用户决策（2026-12-27）：涉及 CI 流程的暂时都本地运行——本脚本在
# colima VM 内执行与 GitHub Actions 相同的检查（build/test/clippy/
# fmt/release 构建产物），仓库推送 GitHub 后 workflow 与本地脚本
# 并行生效。
#
# 用法: scripts/ci.sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "== [1/5] build =="
./scripts/dev.sh build --workspace

echo "== [2/5] test =="
./scripts/dev.sh test --workspace

echo "== [3/5] clippy (-D warnings) =="
./scripts/dev.sh clippy --workspace --all-targets -- -D warnings

echo "== [4/5] fmt =="
# fmt 为纯文本处理，宿主机执行即可（与 VM 内一致）
cargo fmt --all -- --check

echo "== [5/5] release build (构建产物) =="
./scripts/dev.sh build --release --workspace

echo "CI: all checks passed"
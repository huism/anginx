#!/bin/sh
# 在 colima VM 内执行命令（默认工作目录 = 项目根目录）。
# 用法:
#   scripts/dev.sh                  # = VM 内 cargo build
#   scripts/dev.sh test             # = VM 内 cargo test
#   scripts/dev.sh fmt / clippy     # = VM 内 cargo fmt / cargo clippy
#   scripts/dev.sh <cargo 子命令> [参数...]   # cargo 参数透传
# 注意: 本脚本是 cargo 包装器（自动前缀 cargo）；
#       非 cargo 命令请直接用 colima ssh。
# 注意: colima 将宿主机 $HOME 挂载进 VM，故项目路径在 VM 内不变。
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

if [ $# -eq 0 ]; then
    set -- build
fi

# 注意：colima ssh 把参数原样传递，复合命令必须用 bash -c 包装；
# cargo 由 rustup 安装于 ~/.cargo/bin，显式前置 PATH。
# （教训：不带 cargo 前缀时，`dev.sh test` 会命中 bash 内建 test 命令）
colima ssh -- bash -c "export PATH=\"\$HOME/.cargo/bin:\$PATH\"; cd '$ROOT'; cargo $*"
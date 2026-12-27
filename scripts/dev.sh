#!/bin/sh
# 在 colima VM 内执行命令（默认工作目录 = 项目根目录）。
# 用法:
#   scripts/dev.sh build            # cargo build
#   scripts/dev.sh test             # cargo test
#   scripts/dev.sh fmt / clippy     # cargo fmt / cargo clippy
#   scripts/dev.sh <cmd> [args...]  # 其他命令原样在 VM 内执行
# 注意: colima 将宿主机 $HOME 挂载进 VM，故项目路径在 VM 内不变。
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

if [ $# -eq 0 ]; then
    set -- cargo build
fi

# 注意：colima ssh 把参数原样传递，复合命令必须用 bash -c 包装；
# cargo 由 rustup 安装于 ~/.cargo/bin，显式前置 PATH。
colima ssh -- bash -c "export PATH=\"\$HOME/.cargo/bin:\$PATH\"; cd '$ROOT'; $*"
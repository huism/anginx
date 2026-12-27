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

# cargo 由 rustup 安装于 ~/.cargo/bin，login shell 未必加载，显式前置 PATH
colima ssh -- "export PATH=\"\$HOME/.cargo/bin:\$PATH\" && cd '$ROOT' && $*"
#!/bin/sh
# 在 colima VM 内初始化工具链（幂等，可重复执行）。
# 用法（宿主机）: colima ssh -- bash ~/code/ioring_nginx/scripts/vm-setup.sh
# 或先 colima start 后: scripts/vm-setup-remote.sh（若存在）
set -eu

echo "== [1/4] 内核版本检查（io_uring 需 >= 5.10）=="
uname -r

echo "== [2/4] 构建依赖 =="
if ! command -v cc >/dev/null 2>&1; then
    sudo apt-get update -qq
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential ca-certificates
else
    echo "cc 已存在，跳过"
fi

echo "== [3/4] Rust 工具链 =="
if ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- \
        -y --default-toolchain stable --profile minimal
fi
export PATH="$HOME/.cargo/bin:$PATH"
rustc --version
cargo --version

echo "== [4/4] io_uring 可用性探测 =="
PROBE="$(mktemp -d)/probe.c"
cat > "$PROBE" <<'EOF'
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <linux/io_uring.h>

int main(void) {
    struct io_uring_params p;
    memset(&p, 0, sizeof(p));
    long fd = syscall(SYS_io_uring_setup, 8, &p);
    if (fd < 0) { perror("io_uring_setup"); return 1; }
    printf("io_uring OK (fd=%ld features=%#x)\n", fd, p.features);
    close((int)fd);
    return 0;
}
EOF
cc -o /tmp/ioring-probe "$PROBE" && /tmp/ioring-probe && rm -f /tmp/ioring-probe "$PROBE"

echo "== VM 环境就绪 =="
#!/bin/sh
# 本地 CI 流水线（对照 .github/workflows/ci.yml 的检查项）。
#
# 直接在 Linux 上运行（cargo 原生执行）。阶段设计（效率优先）：
#
#   [1] preflight   cargo fetch——依赖一次性下载缓存（避免后续步骤
#                   中途解析/下载）
#   [2] fmt         cargo fmt --check——后台并行（不占 cargo 构建锁，
#                   与编译步骤真并行）
#   [3] test        cargo test --workspace——主编译 + 全量测试
#                   （独立 build 步骤已并入：clippy --all-targets +
#                   test + release 三态合覆盖全部编译形态，避免重复
#                   编译）
#   [4] clippy      cargo clippy -D warnings（复用共享 target 缓存——
#                   不 clean、不重复下载）
#   [5] release     cargo build --release（发布产物）
#   [6] deliver     **并行**：deb/rpm 打包 ∥ release 二进制冒烟
#                   （-t 配置校验 + 短暂真实服务 curl 验证）
#
# 并发说明：cargo 各步骤共享 target 目录（构建锁串行化——共享缓存
# 才是效率关键，并行 cargo 反而互相等待）；真并行发生在 fmt（无
# cargo 锁）与交付阶段（打包/冒烟均只读 release 产物）。
#
# 用法: scripts/ci.sh [--skip-package]
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SKIP_PACKAGE=0
[ "${1:-}" = "--skip-package" ] && SKIP_PACKAGE=1

T0=$(date +%s)
elapsed() { echo "(+$(( $(date +%s) - T0 ))s)"; }

# fmt 后台并行（第 2 步启动，末步收口）。set +e：fmt 失败时子 shell
# 不得被继承的 -e 提前终止——rc 文件必须落盘，主脚本 wait 后才能
# 打出诊断（否则 set -eu 下 wait 非零直接静默退出）
fmt_bg() {
    set +e
    cargo fmt --all -- --check > /tmp/anginx-ci-fmt.log 2>&1
    echo $? > /tmp/anginx-ci-fmt.rc
}

echo "== [1/6] preflight: cargo fetch $(elapsed) =="
cargo fetch

echo "== [2/6] fmt check（后台并行） $(elapsed) =="
fmt_bg &
FMT_PID=$!

echo "== [3/6] test --workspace $(elapsed) =="
cargo test --workspace

echo "== [4/6] clippy -D warnings $(elapsed) =="
cargo clippy --workspace --all-targets -- -D warnings

echo "== [5/6] release build $(elapsed) =="
cargo build --release --workspace

# ---- 交付阶段：fmt 收口 + 打包 ∥ 冒烟（并行） ----

echo "== [6/6] deliver: fmt 收口 + 打包 ∥ release 冒烟 $(elapsed) =="

wait $FMT_PID || true # 子 shell 已自收口（rc 落盘）；退出码在此判定
FMT_RC=$(cat /tmp/anginx-ci-fmt.rc 2>/dev/null || echo 1)
if [ "$FMT_RC" != "0" ]; then
    echo "fmt check FAILED:"
    cat /tmp/anginx-ci-fmt.log
    rm -f /tmp/anginx-ci-fmt.log /tmp/anginx-ci-fmt.rc
    exit 1
fi
echo "fmt: ok"

# 冒烟（后台）：release 二进制 -t 校验 + 短暂真实服务
smoke_bg() {
    BIN="$ROOT/target/release/anginx"
    SMOKE_DIR="$(mktemp -d)"
    trap 'rm -rf "$SMOKE_DIR"' EXIT
    printf '<p>smoke</p>\n' > "$SMOKE_DIR/index.html"
    cat > "$SMOKE_DIR/nginx.conf" <<EOF
events {}
http {
    server {
        listen 127.0.0.1:18321;
        root $SMOKE_DIR;
        index index.html;
    }
}
EOF
    "$BIN" -t -c "$SMOKE_DIR/nginx.conf" || exit 1
    "$BIN" -c "$SMOKE_DIR/nginx.conf" -g "daemon off;" &
    SRV=$!
    sleep 1
    BODY=$(curl -s --max-time 5 http://127.0.0.1:18321/ || true)
    kill $SRV 2>/dev/null
    wait $SRV 2>/dev/null || true
    [ "$BODY" = "<p>smoke</p>" ] || { echo "smoke body mismatch: [$BODY]"; exit 1; }
    echo "smoke: ok"
}

if [ "$SKIP_PACKAGE" = "1" ]; then
    smoke_bg
    echo "packaging: skipped (--skip-package)"
else
    smoke_bg &
    SMOKE_PID=$!
    echo "-- deb 打包 --"
    bash "$ROOT/scripts/package-deb.sh"
    echo "-- rpm 打包（rpmbuild 缺失时跳过） --"
    bash "$ROOT/scripts/package-rpm.sh" || true
    wait $SMOKE_PID
fi

rm -f /tmp/anginx-ci-fmt.log /tmp/anginx-ci-fmt.rc
echo "CI: all checks passed $(elapsed)"
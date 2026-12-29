#!/bin/sh
# Local CI pipeline (mirrors the checks in .github/workflows/ci.yml).
#
# Runs directly on Linux (native cargo). Stage design (efficiency-first):
#
#   [1] preflight   cargo fetch — one-shot dependency download cache (avoiding
#                   mid-step resolution/downloads)
#   [2] fmt         cargo fmt --check — background parallel (no cargo build
#                   lock held; truly parallel with the build steps)
#   [3] test        cargo test --workspace — main compile + full tests
#                   (the separate build step is merged in: clippy --all-targets +
#                   test + release together cover all compile shapes, avoiding
#                   repeated compilation)
#   [4] clippy      cargo clippy -D warnings (reuses the shared target cache —
#                   no clean, no repeated downloads)
#   [5] release     cargo build --release (release artifacts)
#   [6] deliver     **parallel**: deb/rpm packaging ∥ release-binary smoke
#                   (-t config check + short-lived real-service curl check)
#
# Concurrency notes: cargo steps share the target directory (the build lock
# serializes them — the shared cache is the efficiency lever; parallel cargo would
# just wait on each other). True parallelism happens in fmt (no cargo lock) and the delivery stage (packaging/smoke only read the release artifacts).
#
# Usage: scripts/ci.sh [--skip-package]
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SKIP_PACKAGE=0
[ "${1:-}" = "--skip-package" ] && SKIP_PACKAGE=1

T0=$(date +%s)
elapsed() { echo "(+$(( $(date +%s) - T0 ))s)"; }

# fmt background parallel (started at step 2, collected at the end). set +e: on fmt
# failure the subshell must not be terminated early by the inherited -e — the rc file
# must land on disk so the main script can print diagnostics after wait (otherwise under set -eu a non-zero wait exits silently)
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

# ---- delivery stage: fmt collection + packaging ∥ smoke (parallel) ----

echo "== [6/6] deliver: fmt 收口 + 打包 ∥ release 冒烟 $(elapsed) =="

wait $FMT_PID || true # subshell already self-collected (rc on disk); exit code decided here
FMT_RC=$(cat /tmp/anginx-ci-fmt.rc 2>/dev/null || echo 1)
if [ "$FMT_RC" != "0" ]; then
    echo "fmt check FAILED:"
    cat /tmp/anginx-ci-fmt.log
    rm -f /tmp/anginx-ci-fmt.log /tmp/anginx-ci-fmt.rc
    exit 1
fi
echo "fmt: ok"

# smoke (background): release-binary -t check + short-lived real service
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

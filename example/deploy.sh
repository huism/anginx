#!/usr/bin/env bash
# ============================================================
# anginx demo-site one-click deploy (runs directly on Linux; io_uring is
# Linux-only — environment prep see docs/development.md).
#
# Steps: release build → generate certs/large file → start backend API
#       → config check (-t) → start anginx (-d daemon)
#       → readiness self-check → print access instructions.
#
# Idempotent: repeated runs stop the old instance first, then redeploy.
# ============================================================
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
cd "$ROOT"

[ "$(uname -s)" = "Linux" ] || { echo "!! 需要 Linux（io_uring）——见 docs/development.md"; exit 1; }

echo "== [1/6] release 构建（cargo build --release）=="
cargo build --release

echo "== [2/6] 准备运行目录 / 自签证书 / 演示大文件 =="
mkdir -p "$HERE/run" "$HERE/certs" "$HERE/www/downloads"
if [ ! -f "$HERE/certs/server.crt" ] || [ ! -f "$HERE/certs/server.key" ]; then
    # $HERE-based paths (CWD is repo root here; relative certs/ would not exist)
    openssl req -x509 -newkey rsa:2048 \
        -keyout "$HERE/certs/server.key" -out "$HERE/certs/server.crt" -days 365 -nodes \
        -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' 2>/dev/null || {
        echo "!! 自签证书生成失败（openssl 不可用?）"; exit 1; }
fi
if [ ! -f "$HERE/www/downloads/large.bin" ]; then
    head -c 1048576 /dev/urandom > "$HERE/www/downloads/large.bin"
    echo "   已生成 www/downloads/large.bin（1 MiB 随机内容）"
fi

echo "== [3/6] 停旧实例（幂等重部署）=="
"$HERE/stop.sh" >/dev/null 2>&1 || true

echo "== [4/6] 启动后端 API + 压测控制面（python3，:18082 / :18090）=="
# backgrounding: nohup as a standalone statement + stdin/stdout/stderr fully redirected (detached from session)
cd "$HERE"
nohup python3 backend/api.py 18082 > run/backend.log 2>&1 < /dev/null &
echo $! > run/backend.pid
# wait for the backend port to be ready (stop.sh's TERM is async — avoid bind races with the old instance)
backend_ready=0
for _ in $(seq 1 30); do
    if curl -sf -m 1 -o /dev/null http://127.0.0.1:18082/api/stats; then
        backend_ready=1
        break
    fi
    sleep 0.2
done
if [ "$backend_ready" != "1" ]; then
    echo "!! 后端 18082 未就绪——查看 run/backend.log"
    exit 1
fi
# visual bench control plane (example/bench/serve.py) — best-effort: the demo
# site itself works without it (the dashboard reports the control plane down)
nohup python3 bench/serve.py 18090 > run/bench-ui.log 2>&1 < /dev/null &
echo $! > run/bench-ui.pid
bench_ready=0
for _ in $(seq 1 20); do
    if curl -sf -m 1 -o /dev/null http://127.0.0.1:18090/api/status; then
        bench_ready=1
        break
    fi
    sleep 0.2
done
[ "$bench_ready" = "1" ] || echo "?? 压测控制面 18090 未就绪——查看 run/bench-ui.log（不影响主站）"
cd "$ROOT"

echo "== [5/6] 配置检查 + 启动 anginx（-d daemon）=="
# relative paths inside conf (run/, www/, certs/) resolve against CWD — run inside example/
cd "$HERE"
"$ROOT/target/release/anginx" -t -c conf/nginx.conf -p .
"$ROOT/target/release/anginx" -d -c conf/nginx.conf -p .
cd "$ROOT"

echo "== [6/6] 就绪自检 =="
ready=0
for _ in $(seq 1 30); do
    if curl -sf -m 2 -o /dev/null http://127.0.0.1:18080/; then
        ready=1
        break
    fi
    sleep 0.3
done
if [ "$ready" != "1" ]; then
    echo "!! 18080 未就绪——查看 example/run/error.log 与 example/run/backend.log"
    exit 1
fi
# smoke: one check each for proxy / TLS (proxy path retried — upstream connection may lag)
smoke_ok=0
for _ in $(seq 1 10); do
    if curl -sf -m 3 http://127.0.0.1:18080/api/echo >/dev/null; then
        smoke_ok=1
        break
    fi
    sleep 0.3
done
[ "$smoke_ok" = "1" ] || { echo "!! /api/echo 冒烟失败"; exit 1; }
curl -sfk -m 3 https://127.0.0.1:18443/ >/dev/null || echo "?? TLS 冒烟失败（检查 certs/）"

cat <<EOF

============================================================
 部署完成 ✅
============================================================
 主站:        http://127.0.0.1:18080/
 alternate:   http://127.0.0.1:18081/  （或 Host: alt.local @ 18080）
 TLS + h2:    https://127.0.0.1:18443/  （curl -k --http2）
 h2c:         curl --http2-prior-knowledge http://127.0.0.1:18080/
 后端计数:    http://127.0.0.1:18080/api/stats
 可视化压测:  http://127.0.0.1:18080/bench/  （控制面 :18090，deploy.sh 已启动）

 功能测试:    example/test.sh
 停止服务:    example/stop.sh
 功能地图:    example/README.md
============================================================
EOF

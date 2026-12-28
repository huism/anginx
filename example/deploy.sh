#!/usr/bin/env bash
# ============================================================
# iouring-nginx 演示站一键部署（Linux 直接执行；io_uring 仅
# Linux——macOS 宿主经本地 colima 辅助脚本运行时，本脚本须在
# Linux 环境内执行，见 docs/development.md）。
#
# 步骤：release 构建 → 生成证书/大文件 → 启动后端 API
#       → 配置检查（-t）→ 启动 iouring-nginx（-d daemon）
#       → 就绪自检 → 打印访问方式。
#
# 幂等：重复执行会先停旧实例再重新部署。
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
    openssl req -x509 -newkey rsa:2048 \
        -keyout certs/server.key -out certs/server.crt -days 365 -nodes \
        -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' 2>/dev/null
fi
if [ ! -f "$HERE/www/downloads/large.bin" ]; then
    head -c 1048576 /dev/urandom > www/downloads/large.bin
    echo "   已生成 www/downloads/large.bin（1 MiB 随机内容）"
fi

echo "== [3/6] 停旧实例（幂等重部署）=="
"$HERE/stop.sh" >/dev/null 2>&1 || true

echo "== [4/6] 启动后端 API（python3，127.0.0.1:18082）=="
# 后台化：nohup 单独成句 + stdin/stdout/stderr 全重定向（脱离会话）
cd "$HERE"
nohup python3 backend/api.py 18082 > run/backend.log 2>&1 < /dev/null &
echo $! > run/backend.pid
# 等待后端端口就绪（stop.sh 的 TERM 异步——避免与旧实例 bind 竞态）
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
cd "$ROOT"

echo "== [5/6] 配置检查 + 启动 iouring-nginx（-d daemon）=="
# conf 内相对路径（run/、www/、certs/）按 CWD 解析——在 example/ 内执行
cd "$HERE"
"$ROOT/target/release/iouring-nginx" -t -c conf/nginx.conf -p .
"$ROOT/target/release/iouring-nginx" -d -c conf/nginx.conf -p .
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
# 冒烟：代理 / TLS 各验一发（代理路径带重试——上游连接建立可能滞后）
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

 功能测试:    example/test.sh
 停止服务:    example/stop.sh
 功能地图:    example/README.md
============================================================
EOF
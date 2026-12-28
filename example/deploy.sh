#!/usr/bin/env bash
# ============================================================
# iouring-nginx 演示站一键部署（宿主机执行；构建/运行均在
# colima Linux VM 内——io_uring 仅 Linux）。
#
# 步骤：确保 VM → release 构建 → 生成证书/大文件 → 启动后端
#       API → 配置检查（-t）→ 启动 iouring-nginx（-d daemon）
#       → 就绪自检 → 打印访问方式。
#
# 幂等：重复执行会先停旧实例再重新部署。
# ============================================================
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
cd "$ROOT"

# VM 内执行命令（colima 挂载 $HOME → 路径宿主机/VM 一致）
vm() { colima ssh -- bash -c "$1"; }

echo "== [1/7] 确保 colima VM 运行 =="
if ! colima status >/dev/null 2>&1; then
    echo "   启动 colima（--runtime none，见 docs/development.md）…"
    colima start --cpu 4 --memory 4 --disk 20 --runtime none
fi

echo "== [2/7] release 构建（VM 内 cargo build --release）=="
scripts/dev.sh build --release

echo "== [3/7] 准备运行目录 / 自签证书 / 演示大文件 =="
vm "cd '$HERE' && mkdir -p run certs www/downloads"
vm "cd '$HERE' && [ -f certs/server.crt ] || openssl req -x509 -newkey rsa:2048 \
    -keyout certs/server.key -out certs/server.crt -days 365 -nodes \
    -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' 2>/dev/null"
vm "cd '$HERE' && [ -f certs/server.key ] || openssl req -x509 -newkey rsa:2048 \
    -keyout certs/server.key -out certs/server.crt -days 365 -nodes \
    -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' 2>/dev/null"
if [ ! -f "$HERE/www/downloads/large.bin" ]; then
    vm "cd '$HERE' && head -c 1048576 /dev/urandom > www/downloads/large.bin"
    echo "   已生成 www/downloads/large.bin（1 MiB 随机内容）"
fi

echo "== [4/7] 停旧实例（幂等重部署）=="
"$HERE/stop.sh" >/dev/null 2>&1 || true

echo "== [5/7] 启动后端 API（python3，127.0.0.1:18082）=="
# 完全脱离 ssh 会话：nohup 单独后台化（`cd && nohup ... &` 会把整条
# 复合命令放进后台子 shell——子 shell 持有 ssh 管道导致挂起）；
# stdin/stdout/stderr 全重定向，否则 colima ssh 等待管道不退出。
vm "cd '$HERE'
nohup python3 backend/api.py 18082 > run/backend.log 2>&1 < /dev/null &
echo \$! > run/backend.pid"

echo "== [6/7] 配置检查 + 启动 iouring-nginx（-d daemon）=="
vm "cd '$HERE' && '$ROOT/target/release/iouring-nginx' -t -c conf/nginx.conf -p ."
vm "cd '$HERE' && '$ROOT/target/release/iouring-nginx' -d -c conf/nginx.conf -p ."

echo "== [7/7] 就绪自检 =="
ready=0
for _ in $(seq 1 30); do
    if curl -sf -m 2 -o /dev/null http://127.0.0.1:18080/; then
        ready=1
        break
    fi
    sleep 0.3
done
if [ "$ready" != "1" ]; then
    echo "!! 18080 未就绪——查看 run/error.log 与 run/backend.log"
    exit 1
fi
# 冒烟：代理 / TLS 各验一发
curl -sf -m 3 http://127.0.0.1:18080/api/echo >/dev/null || { echo "!! /api/echo 冒烟失败"; exit 1; }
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

 （colima 已把 VM 端口转发到宿主机 localhost——浏览器直接访问即可）

 功能测试:    example/test.sh
 停止服务:    example/stop.sh
 功能地图:    example/README.md
============================================================
EOF
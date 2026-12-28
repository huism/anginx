#!/usr/bin/env bash
# ============================================================
# 停止演示实例（iouring-nginx master + 后端 API）。
# 幂等：无进程时静默成功。
# ============================================================
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"

colima status >/dev/null 2>&1 || { echo "colima 未运行（无需停止）"; exit 0; }

colima ssh -- bash -c "
cd '$HERE' || exit 0
# iouring-nginx master（TERM → worker 即时退出；升级链兜底 KILL）
if [ -f run/nginx.pid ]; then
    pid=\$(cat run/nginx.pid 2>/dev/null || true)
    if [ -n \"\$pid\" ] && kill -0 \"\$pid\" 2>/dev/null; then
        kill -TERM \"\$pid\" 2>/dev/null || true
        for _ in \$(seq 1 20); do
            kill -0 \"\$pid\" 2>/dev/null || break
            sleep 0.2
        done
        kill -0 \"\$pid\" 2>/dev/null && kill -KILL \"\$pid\" 2>/dev/null || true
        echo 'iouring-nginx 已停止'
    fi
    rm -f run/nginx.pid
fi
# 后端 API
if [ -f run/backend.pid ]; then
    pid=\$(cat run/backend.pid 2>/dev/null || true)
    [ -n \"\$pid\" ] && kill \"\$pid\" 2>/dev/null || true
    rm -f run/backend.pid
    echo '后端 API 已停止'
fi
# 兜底：清掉可能残留的演示进程（按命令行特征匹配；[x] 防 pkill -f
# 自匹配本 shell 命令行）
pkill -f '[i]ouring-nginx -d -c conf/nginx.conf' 2>/dev/null || true
pkill -f '[b]ackend/api.py 18082' 2>/dev/null || true
exit 0
"
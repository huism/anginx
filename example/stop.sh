#!/usr/bin/env bash
# ============================================================
# stop the demo instance (anginx master + backend API). Runs directly on Linux.
# Idempotent: silently succeeds when no process exists.
# ============================================================
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE"

# anginx master (TERM → workers exit immediately; upgrade chain falls back to KILL)
if [ -f run/nginx.pid ]; then
    pid=$(cat run/nginx.pid 2>/dev/null || true)
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        kill -TERM "$pid" 2>/dev/null || true
        for _ in $(seq 1 20); do
            kill -0 "$pid" 2>/dev/null || break
            sleep 0.2
        done
        kill -0 "$pid" 2>/dev/null && kill -KILL "$pid" 2>/dev/null || true
        echo 'anginx 已停止'
    fi
    rm -f run/nginx.pid
fi
# backend API
if [ -f run/backend.pid ]; then
    pid=$(cat run/backend.pid 2>/dev/null || true)
    [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
    rm -f run/backend.pid
    echo '后端 API 已停止'
fi
# bench control plane (serve.py's SIGTERM handler stops any bench subject servers)
if [ -f run/bench-ui.pid ]; then
    pid=$(cat run/bench-ui.pid 2>/dev/null || true)
    [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
    rm -f run/bench-ui.pid
    echo '压测控制面已停止'
fi
# bench subject servers (normally stopped by serve.py's handler — leftover
# cleanup for unclean kills; pidfiles recorded by the bench engine)
for pf in bench/run/origin.pid bench/run/nginx-test.pid bench/run/our.pid; do
    if [ -f "$pf" ]; then
        pid=$(cat "$pf" 2>/dev/null || true)
        [ -n "$pid" ] && kill -TERM "$pid" 2>/dev/null || true
        rm -f "$pf"
    fi
done
# fallback: clean up possibly-leftover demo processes (matched by command-line signature; [x] prevents
# pkill -f self-matching this shell's command line)
pkill -f '[i]ouring-nginx -d -c' 2>/dev/null || true
pkill -f '[b]ackend/api.py 18082' 2>/dev/null || true
pkill -f '[b]ench/serve.py' 2>/dev/null || true
exit 0

#!/bin/sh
# anginx install script (runs directly on Linux; mirrors the nginx `make install` layout).
#
# Layout (cf. the nginx compile-time prefix default /usr/local):
#   $PREFIX/bin/anginx        binary
#   $PREFIX/conf/nginx.conf   reference config (not overwritten if present — cf.
#                             nginx install not overwriting existing config)
#   $PREFIX/logs/             log directory (base for pid/error/access relative paths)
#   $PREFIX/html/             static root (server root html relative to prefix)
#   /etc/systemd/system/anginx.service  systemd unit (when systemd exists)
#
# Usage:
#   cargo build --release -p ngx-main
#   sudo PREFIX=/usr/local scripts/install.sh
# Uninstall:
#   sudo PREFIX=/usr/local scripts/install.sh --uninstall
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PREFIX="${PREFIX:-/usr/local}"
BIN="$ROOT/target/release/anginx"
UNIT_NAME="anginx.service"

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$PREFIX/bin/anginx"
    if [ -f "/etc/systemd/system/$UNIT_NAME" ]; then
        systemctl disable anginx 2>/dev/null || true
        rm -f "/etc/systemd/system/$UNIT_NAME"
        systemctl daemon-reload 2>/dev/null || true
    fi
    echo "anginx uninstalled from $PREFIX (conf/logs/html 保留——对照 nginx 不删用户数据)"
    exit 0
fi

[ -x "$BIN" ] || {
    echo "未找到 release 二进制：先 cargo build --release -p ngx-main" >&2
    exit 1
}

# /usr prefix requires root (cf. the nginx make install root requirement)
case "$PREFIX" in
    /usr/*) [ "$(id -u)" = "0" ] || { echo "需要 root（$PREFIX）" >&2; exit 1; } ;;
esac

install -d "$PREFIX/bin" "$PREFIX/conf" "$PREFIX/logs" "$PREFIX/html"
install -m 755 "$BIN" "$PREFIX/bin/anginx"
# config: not overwritten if present (cf. nginx install semantics — user config wins)
if [ ! -f "$PREFIX/conf/nginx.conf" ]; then
    install -m 644 "$ROOT/conf/nginx.conf" "$PREFIX/conf/nginx.conf"
fi

# systemd unit (when present and writable — cf. root install semantics; @PREFIX@ placeholder replaced)
if [ -d /etc/systemd/system ] && [ -w /etc/systemd/system ]; then
    install -m 644 "$ROOT/packaging/systemd/anginx.service" "/etc/systemd/system/$UNIT_NAME"
    sed -i "s|@PREFIX@|$PREFIX|g" "/etc/systemd/system/$UNIT_NAME"
    systemctl daemon-reload 2>/dev/null || true
    echo "systemd 单元已装：systemctl enable --now anginx"
fi

echo "anginx 已安装：$PREFIX/bin/anginx"
echo "配置：$PREFIX/conf/nginx.conf（工作目录 $PREFIX——相对路径 logs/html 以此为基）"
echo "手动运行：cd $PREFIX && $PREFIX/bin/anginx"

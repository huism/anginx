#!/bin/sh
# anginx 安装脚本（Linux 直接运行；对照 nginx `make install` 布局）。
#
# 布局（对照 nginx 编译期 prefix 缺省 /usr/local）：
#   $PREFIX/bin/anginx        二进制
#   $PREFIX/conf/nginx.conf   参考配置（已存在则不覆盖——对照
#                             nginx 安装不覆盖既有配置）
#   $PREFIX/logs/             日志目录（pid/error/access 相对路径基）
#   $PREFIX/html/             静态根（server root html 相对 prefix）
#   /etc/systemd/system/anginx.service  systemd 单元（存在 systemd 时）
#
# 用法：
#   cargo build --release -p ngx-main
#   sudo PREFIX=/usr/local scripts/install.sh
# 卸载：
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

# /usr 前缀需 root（对照 nginx make install 的 root 要求）
case "$PREFIX" in
    /usr/*) [ "$(id -u)" = "0" ] || { echo "需要 root（$PREFIX）" >&2; exit 1; } ;;
esac

install -d "$PREFIX/bin" "$PREFIX/conf" "$PREFIX/logs" "$PREFIX/html"
install -m 755 "$BIN" "$PREFIX/bin/anginx"
# 配置：已存在不覆盖（对照 nginx 安装语义——用户配置优先）
if [ ! -f "$PREFIX/conf/nginx.conf" ]; then
    install -m 644 "$ROOT/conf/nginx.conf" "$PREFIX/conf/nginx.conf"
fi

# systemd 单元（存在且可写时——对照 root 安装语义；@PREFIX@ 占位替换）
if [ -d /etc/systemd/system ] && [ -w /etc/systemd/system ]; then
    install -m 644 "$ROOT/packaging/systemd/anginx.service" "/etc/systemd/system/$UNIT_NAME"
    sed -i "s|@PREFIX@|$PREFIX|g" "/etc/systemd/system/$UNIT_NAME"
    systemctl daemon-reload 2>/dev/null || true
    echo "systemd 单元已装：systemctl enable --now anginx"
fi

echo "anginx 已安装：$PREFIX/bin/anginx"
echo "配置：$PREFIX/conf/nginx.conf（工作目录 $PREFIX——相对路径 logs/html 以此为基）"
echo "手动运行：cd $PREFIX && $PREFIX/bin/anginx"
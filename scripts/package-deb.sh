#!/bin/sh
# anginx minimal .deb packaging (runs directly on Linux; dpkg-deb route — no
# debhelper dependency). Artifact: dist/anginx_<version>_<arch>.deb
#
# Layout mirrors install.sh: usr/local/bin + usr/local/conf + usr/local/logs
# + systemd unit (etc/systemd/system, @PREFIX@ expanded).
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/anginx"
VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | sed 's/.*"\(.*\)".*/\1/')"
ARCH="$(uname -m)"
case "$ARCH" in
    x86_64) DEBARCH=amd64 ;;
    aarch64) DEBARCH=arm64 ;;
    *) DEBARCH="$ARCH" ;;
esac

[ -x "$BIN" ] || {
    echo "未找到 release 二进制：先 cargo build --release -p ngx-main" >&2
    exit 1
}
command -v dpkg-deb >/dev/null 2>&1 || {
    echo "dpkg-deb 缺失（Debian/Ubuntu 基线自带）" >&2
    exit 1
}

STAGE="$ROOT/dist/deb-stage/anginx_${VERSION}_${DEBARCH}"
rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" \
    "$STAGE/usr/local/bin" \
    "$STAGE/usr/local/conf" \
    "$STAGE/usr/local/logs" \
    "$STAGE/etc/systemd/system"

install -m 755 "$BIN" "$STAGE/usr/local/bin/anginx"
install -m 644 "$ROOT/conf/nginx.conf" "$STAGE/usr/local/conf/nginx.conf"
sed "s|@PREFIX@|/usr/local|g" "$ROOT/packaging/systemd/anginx.service" \
    > "$STAGE/etc/systemd/system/anginx.service"
sed -e "s|@VERSION@|$VERSION|g" -e "s|@ARCH@|$DEBARCH|g" \
    "$ROOT/packaging/deb/control.template" > "$STAGE/DEBIAN/control"
# control trailing-newline guarantee (dpkg-deb parsing requirement)
tail -c1 "$STAGE/DEBIAN/control" | read -r _ || echo >> "$STAGE/DEBIAN/control"

mkdir -p "$ROOT/dist"
DPKG_DEB="$STAGE" dpkg-deb --build "$STAGE" "$ROOT/dist/anginx_${VERSION}_${DEBARCH}.deb" >/dev/null
echo "打包完成：dist/anginx_${VERSION}_${DEBARCH}.deb"

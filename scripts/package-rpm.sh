#!/bin/sh
# anginx minimal .rpm packaging (runs directly on Linux; rpmbuild route).
# Artifact: dist/anginx-<version>.<arch>.rpm (rpmbuild outputs to ~/rpmbuild/RPMS).
# when rpmbuild is missing, notify and exit (non-blocking — the deb/script install route still works).
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/anginx"
VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | sed 's/.*"\(.*\)".*/\1/')"

[ -x "$BIN" ] || {
    echo "未找到 release 二进制：先 cargo build --release -p ngx-main" >&2
    exit 1
}
command -v rpmbuild >/dev/null 2>&1 || {
    echo "rpmbuild 缺失（sudo apt-get install rpmbuild）——跳过 rpm 打包" >&2
    exit 0
}

SOURCES="$ROOT/dist/rpm-sources"
rm -rf "$SOURCES"
mkdir -p "$SOURCES"
install -m 755 "$BIN" "$SOURCES/anginx"
install -m 644 "$ROOT/conf/nginx.conf" "$SOURCES/nginx.conf"
sed "s|@PREFIX@|/usr/local|g" "$ROOT/packaging/systemd/anginx.service" \
    > "$SOURCES/anginx.service"

rpmbuild -bb \
    --define "_topdir $ROOT/dist/rpm" \
    --define "_sourcedir $SOURCES" \
    --define "_version $VERSION" \
    --define "__arch_compat 1" \
    "$(sed "s|@VERSION@|$VERSION|g" "$ROOT/packaging/rpm/anginx.spec")"
echo "rpm 打包完成：dist/rpm/RPMS/"

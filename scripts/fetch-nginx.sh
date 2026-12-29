#!/bin/sh
# download nginx reference source into vendor/ (gitignored, for research reference only)
# usage: scripts/fetch-nginx.sh [version]  default 1.27.4 (stable)
set -eu

VERSION="${1:-1.27.4}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VENDOR="$ROOT/vendor"

mkdir -p "$VENDOR"
cd "$VENDOR"

TARBALL="nginx-${VERSION}.tar.gz"
if [ ! -f "$TARBALL" ]; then
    echo "downloading nginx ${VERSION} ..."
    curl -sSL -o "$TARBALL" "https://nginx.org/download/${TARBALL}"
fi

if [ ! -d "nginx-${VERSION}" ]; then
    tar xzf "$TARBALL"
fi

echo "nginx source ready: $VENDOR/nginx-${VERSION}"

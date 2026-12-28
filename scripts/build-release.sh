#!/usr/bin/env bash
# 本地一键生成当前主机平台的发布包（其它平台由 .github/workflows/release.yml 自动生成）。
# 用法: bash scripts/build-release.sh [tag]  默认 tag = v$(Cargo.toml version)
set -euo pipefail

cd "$(dirname "$0")/.."

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
TAG=${1:-"v$VERSION"}
HOST=$(rustc -vV | sed -n 's/^host: //p')
TARGET=${TARGET:-$HOST}
DIST=dist
PKG=$(mktemp -d "${TMPDIR:-/tmp}/rttar-pkg.XXXXXX")
trap 'rm -rf "$PKG"' EXIT

echo "==> quality gate"
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets

echo "==> build $TARGET"
cargo build --release --locked --target "$TARGET"
BIN="target/$TARGET/release/rttar"
test -x "$BIN"

mkdir -p "$DIST"
cp "$BIN" "$PKG/rttar"
cp README.md LICENSE-MIT LICENSE-APACHE "$PKG/"
FILE="$DIST/rttar-${TAG}-${TARGET}.tar.gz"
tar -czf "$FILE" -C "$PKG" rttar README.md LICENSE-MIT LICENSE-APACHE

if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$FILE" | sed 's|  .*/|  |' > "$FILE.sha256"
else
  shasum -a 256 "$FILE" | sed 's|  .*/|  |' > "$FILE.sha256"
fi

echo "==> done"
ls -lh "$FILE" "$FILE.sha256"
cat "$FILE.sha256"

#!/usr/bin/env bash
set -euo pipefail

TARGET="${1:-}"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1)"
if [[ -n "$TARGET" ]]; then
  cargo build --release --locked --target "$TARGET" -p mawv -p mawvd
  BIN_DIR="target/$TARGET/release"
  SUFFIX="$TARGET"
else
  cargo build --release --locked -p mawv -p mawvd
  BIN_DIR="target/release"
  SUFFIX="$(rustc -vV | sed -n 's/^host: //p')"
fi

OUT="dist/mawv-${VERSION}-${SUFFIX}"
mkdir -p "$OUT"
cp "$BIN_DIR/mawv" "$BIN_DIR/mawvd" "$OUT/"
cp README.md "$OUT/"
if [[ -f LICENSE ]]; then cp LICENSE "$OUT/"; fi
cp -R plugins/herdr-mawv "$OUT/"
cp packaging/mawvd.service "$OUT/"
tar -C dist -czf "$OUT.tar.gz" "$(basename "$OUT")"
shasum -a 256 "$OUT.tar.gz" > "$OUT.tar.gz.sha256"
echo "$OUT.tar.gz"

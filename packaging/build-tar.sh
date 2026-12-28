#!/usr/bin/env bash
# Build dist/zpad-<version>-linux-x86_64.tar.gz from the workspace release binary.
#
#   ./packaging/build-tar.sh              # version from cargo metadata
#   ./packaging/build-tar.sh 0.2.0        # explicit version
#   VERSION=0.2.0 ./packaging/build-tar.sh
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/zpad"
SERVER_BIN="$ROOT/target/release/zpad-server"
case "$(uname -m)" in
  x86_64) MACHINE="x86_64" ;;
  aarch64 | arm64) MACHINE="aarch64" ;;
  *) MACHINE="$(uname -m)" ;;
esac
SERVER_NAME="zpad-server-Linux-${MACHINE}"
ASSET_SVG="$ROOT/assets/zpad.svg"
ASSET_PNG="$ROOT/assets/zpad-256.png"
DIST="$ROOT/dist"

die() {
  echo "error: $*" >&2
  exit 1
}

VERSION="${VERSION:-${1:-}}"
if [[ -z "$VERSION" ]]; then
  if command -v cargo >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then
    if VERSION="$(
      cd "$ROOT" &&
        cargo metadata --locked --no-deps --format-version 1 2>/dev/null |
        python3 -c 'import json, sys
metadata = json.load(sys.stdin)
print(next(pkg["version"] for pkg in metadata["packages"] if pkg["name"] == "zpad-app"))'
    )"; then
      :
    else
      VERSION=""
    fi
  fi
fi

# Fallback for hosts without cargo/python3: the workspace package version.
if [[ -z "$VERSION" && -f "$ROOT/Cargo.toml" ]]; then
  VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
fi

[[ -n "$VERSION" ]] || die "could not determine version; pass VERSION=x.y.z or a version argument"
[[ "$VERSION" =~ ^[0-9][0-9A-Za-z.+~:-]*$ ]] || die "invalid version: $VERSION"

if [[ ! -f "$BIN" || ! -f "$SERVER_BIN" ]]; then
  echo "==> release binaries not found; building zpad-app and zpad-server"
  command -v cargo >/dev/null 2>&1 || die "cargo is required to build target/release/zpad"
  (cd "$ROOT" && cargo build --locked --release -p zpad-app -p zpad-server)
fi
[[ -f "$BIN" ]] || die "release binary not found: $BIN"
[[ -f "$SERVER_BIN" ]] || die "remote server binary not found: $SERVER_BIN"

if [[ ! -f "$ASSET_PNG" ]]; then
  [[ -f "$ASSET_SVG" ]] || die "missing icon asset: $ASSET_SVG"
  if command -v convert >/dev/null 2>&1; then
    convert -background none "$ASSET_SVG" -resize 256x256 "PNG32:$ASSET_PNG"
  elif command -v magick >/dev/null 2>&1; then
    magick -background none "$ASSET_SVG" -resize 256x256 "PNG32:$ASSET_PNG"
  else
    die "assets/zpad-256.png is missing and neither ImageMagick command is available"
  fi
fi

for asset in "$ASSET_SVG" "$ASSET_PNG" "$ROOT/packaging/zpad.desktop" \
  "$ROOT/packaging/zpad-mime.xml" "$ROOT/packaging/install.sh" \
  "$ROOT/packaging/copyright" "$ROOT/README.md"; do
  [[ -f "$asset" ]] || die "missing packaging asset: $asset"
done

WORK="$(mktemp -d "${TMPDIR:-/tmp}/zpad-tar.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/zpad-$VERSION"
install -d "$STAGE"

install -m 0755 "$BIN" "$STAGE/zpad"
install -m 0755 "$SERVER_BIN" "$STAGE/$SERVER_NAME"
install -d "$STAGE/lib/zpad"
install -m 0755 "$SERVER_BIN" "$STAGE/lib/zpad/$SERVER_NAME"
install -m 0644 "$ROOT/packaging/zpad.desktop" "$STAGE/zpad.desktop"
install -m 0644 "$ASSET_SVG" "$STAGE/zpad.svg"
install -m 0644 "$ASSET_PNG" "$STAGE/zpad-256.png"
install -m 0644 "$ROOT/packaging/zpad-mime.xml" "$STAGE/zpad-mime.xml"
install -m 0644 "$ROOT/packaging/copyright" "$STAGE/copyright"
install -m 0644 "$ROOT/README.md" "$STAGE/README.md"
install -m 0755 "$ROOT/packaging/install.sh" "$STAGE/install.sh"

install -d "$DIST"
OUT="$DIST/zpad-${VERSION}-linux-${MACHINE}.tar.gz"
rm -f "$OUT"
tar -C "$WORK" -czf "$OUT" "zpad-$VERSION"

echo "==> built $OUT"
echo "==> contents:"
tar -tzf "$OUT"
echo "==> archive size: $(du -h "$OUT" | awk '{print $1}')"

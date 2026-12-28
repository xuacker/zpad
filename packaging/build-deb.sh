#!/usr/bin/env bash
# Build dist/zpad_<version>_amd64.deb from the workspace release binary.
#
#   ./packaging/build-deb.sh              # version from cargo metadata
#   ./packaging/build-deb.sh 0.2.0        # explicit version
#   VERSION=0.2.0 ./packaging/build-deb.sh
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
PKG_NAME="zpad"
ARCH="amd64"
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

command -v dpkg-deb >/dev/null 2>&1 || die "dpkg-deb is required"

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
[[ "$VERSION" =~ ^[0-9][0-9A-Za-z.+~:-]*$ ]] || die "invalid Debian version: $VERSION"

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
  "$ROOT/packaging/zpad-mime.xml" "$ROOT/packaging/copyright" \
  "$ROOT/assets/fonts/OFL-AtkinsonHyperlegibleMono.txt" \
  "$ROOT/assets/fonts/OFL-AtkinsonHyperlegibleNext.txt"; do
  [[ -f "$asset" ]] || die "missing packaging asset: $asset"
done

WORK="$(mktemp -d "${TMPDIR:-/tmp}/zpad-deb.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
PKGDIR="$WORK/${PKG_NAME}_${VERSION}_${ARCH}"

install -d \
  "$PKGDIR/DEBIAN" \
  "$PKGDIR/usr/bin" \
  "$PKGDIR/usr/lib/zpad" \
  "$PKGDIR/usr/share/applications" \
  "$PKGDIR/usr/share/icons/hicolor/scalable/apps" \
  "$PKGDIR/usr/share/icons/hicolor/256x256/apps" \
  "$PKGDIR/usr/share/mime/packages" \
  "$PKGDIR/usr/share/doc/$PKG_NAME"

install -m 0755 "$BIN" "$PKGDIR/usr/bin/zpad"
install -m 0755 "$SERVER_BIN" "$PKGDIR/usr/lib/zpad/$SERVER_NAME"
install -m 0644 "$ROOT/packaging/zpad.desktop" "$PKGDIR/usr/share/applications/zpad.desktop"
install -m 0644 "$ASSET_SVG" "$PKGDIR/usr/share/icons/hicolor/scalable/apps/zpad.svg"
install -m 0644 "$ASSET_PNG" "$PKGDIR/usr/share/icons/hicolor/256x256/apps/zpad.png"
install -m 0644 "$ROOT/packaging/zpad-mime.xml" "$PKGDIR/usr/share/mime/packages/zpad.xml"
install -m 0644 "$ROOT/packaging/copyright" "$PKGDIR/usr/share/doc/$PKG_NAME/copyright"
install -d "$PKGDIR/usr/share/doc/$PKG_NAME/fonts"
install -m 0644 "$ROOT/assets/fonts/OFL-AtkinsonHyperlegibleMono.txt" "$PKGDIR/usr/share/doc/$PKG_NAME/fonts/"
install -m 0644 "$ROOT/assets/fonts/OFL-AtkinsonHyperlegibleNext.txt" "$PKGDIR/usr/share/doc/$PKG_NAME/fonts/"
install -m 0755 "$ROOT/packaging/postinst" "$PKGDIR/DEBIAN/postinst"

INSTALLED_SIZE="$(du -sk "$PKGDIR" | awk '{print $1}')"

cat >"$PKGDIR/DEBIAN/control" <<EOF
Package: $PKG_NAME
Version: $VERSION
Section: editors
Priority: optional
Architecture: $ARCH
Installed-Size: $INSTALLED_SIZE
Depends: libgtk-3-0 | libgtk-3-0t64, libxkbcommon0, libwayland-client0, libx11-6
Maintainer: ZPad Maintainers <maintainer@example.com>
Homepage: https://github.com/helloxz/zpad
Description: fast, lightweight text and code editor
 ZPad is a Linux-first text and source code editor built with Rust and GPUI.
 It provides syntax highlighting, workspace search and replace, Markdown
 preview, large-file and hex views, snippets, project trees, session
 restore, and SSH remote file editing. It keeps its data in
 ~/.config/zpad-rs.
EOF

(
  cd "$PKGDIR"
  find usr -type f -print0 | sort -z | xargs -0 md5sum
) >"$PKGDIR/DEBIAN/md5sums"

chmod 0755 "$PKGDIR/DEBIAN"
chmod 0644 "$PKGDIR/DEBIAN/control" "$PKGDIR/DEBIAN/md5sums"

install -d "$DIST"
OUT="$DIST/${PKG_NAME}_${VERSION}_${ARCH}.deb"
rm -f "$OUT"
dpkg-deb --build --root-owner-group "$PKGDIR" "$OUT" >/dev/null

echo "==> built $OUT"
dpkg-deb --info "$OUT"
echo "==> package size: $(du -h "$OUT" | awk '{print $1}')"

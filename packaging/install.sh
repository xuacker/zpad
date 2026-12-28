#!/usr/bin/env bash
# Install ZPad from an unpacked release tarball into PREFIX (default /usr/local).
#
#   sudo ./install.sh
#   PREFIX="$HOME/.local" ./install.sh
#   DESTDIR=/tmp/stage ./install.sh     # stage only, do not refresh caches
set -euo pipefail

PREFIX="${PREFIX:-/usr/local}"
DESTDIR="${DESTDIR:-}"
HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DEST="${DESTDIR}${PREFIX}"

if [[ -z "$DESTDIR" ]]; then
  if [[ -d "$PREFIX" && ! -w "$PREFIX" ]]; then
    echo "error: $PREFIX is not writable." >&2
    echo "       Re-run with sudo, or install for one user with:" >&2
    echo "       PREFIX=\"\$HOME/.local\" ./install.sh" >&2
    exit 1
  fi
  if [[ ! -d "$PREFIX" && ! -w "$(dirname -- "$PREFIX")" ]]; then
    echo "error: cannot create $PREFIX." >&2
    echo "       Re-run with sudo, or install for one user with:" >&2
    echo "       PREFIX=\"\$HOME/.local\" ./install.sh" >&2
    exit 1
  fi
fi

install -Dm755 "$HERE/zpad" "$DEST/bin/zpad"
SERVER_BIN="$(find "$HERE/lib/zpad" -maxdepth 1 -name 'zpad-server-*' -type f 2>/dev/null | head -n 1 || true)"
if [[ -n "$SERVER_BIN" ]]; then
  install -Dm755 "$SERVER_BIN" "$DEST/lib/zpad/$(basename "$SERVER_BIN")"
fi
install -Dm644 "$HERE/zpad.desktop" "$DEST/share/applications/zpad.desktop"
install -Dm644 "$HERE/zpad.svg" "$DEST/share/icons/hicolor/scalable/apps/zpad.svg"
install -Dm644 "$HERE/zpad-256.png" "$DEST/share/icons/hicolor/256x256/apps/zpad.png"
install -Dm644 "$HERE/zpad-mime.xml" "$DEST/share/mime/packages/zpad.xml"
install -Dm644 "$HERE/copyright" "$DEST/share/doc/zpad/copyright"
install -Dm644 "$HERE/README.md" "$DEST/share/doc/zpad/README.md"

if [[ -z "$DESTDIR" ]]; then
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DEST/share/applications" || true
  fi
  if command -v update-mime-database >/dev/null 2>&1; then
    update-mime-database "$DEST/share/mime" || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f "$DEST/share/icons/hicolor" 2>/dev/null || true
  fi

  # Making ZPad the default text/code handler is a user-level choice; skip it
  # for root installs (where it would edit root's profile, not the user's) and
  # honor an explicit opt-out.
  if [[ "${EUID:-$(id -u)}" -ne 0 && -z "${ZPAD_NO_DEFAULT_ASSOC:-}" ]] \
      && command -v xdg-mime >/dev/null 2>&1; then
    for type in text/plain text/markdown application/json application/xml \
        text/xml application/x-ini application/toml application/x-yaml \
        application/yaml text/x-csrc text/x-chdr 'text/x-c++src' \
        'text/x-c++hdr' text/x-python text/x-shellscript text/x-java \
        text/javascript text/css text/html text/x-sql application/sql \
        application/x-php application/x-ruby application/x-perl text/x-go \
        text/rust; do
      xdg-mime default zpad.desktop "$type" >/dev/null 2>&1 || true
    done
    echo "Registered ZPad as the default handler (ZPAD_NO_DEFAULT_ASSOC=1 skips)."
  fi
fi

cat <<EOF
ZPad installed under $DEST

Run:
  $PREFIX/bin/zpad [FILE...]

The desktop entry is installed as zpad.desktop; it registers ZPad as a
handler for text and common source files. ZPad keeps its data in
~/.config/zpad-rs and does not touch the Go ZPad data directory.
EOF

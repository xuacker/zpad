# ZPad Linux packaging

This directory contains the desktop integration and Linux distribution
assets for ZPad (Rust/GPUI). The scripts never modify the application
sources and never touch data written by the Go ZPad implementation.

## Contents

| Path | Purpose |
| --- | --- |
| `assets/zpad.svg` | Original scalable ZPad icon |
| `assets/zpad-256.png` | 256x256 PNG rendered from the SVG |
| `packaging/zpad.desktop` | Desktop entry, MIME handler registration, `Exec=zpad %F` |
| `packaging/zpad-mime.xml` | shared-mime-info data installed as `/usr/share/mime/packages/zpad.xml` |
| `packaging/copyright` | Debian copyright file with the AGPL-3.0-only notice |
| `packaging/build-deb.sh` | Builds `dist/zpad_<version>_amd64.deb` |
| `packaging/build-tar.sh` | Builds `dist/zpad-<version>-linux-x86_64.tar.gz` |
| `packaging/install.sh` | Installer included in the tarball (`PREFIX`, `DESTDIR`) |

## Prerequisites

Building a package needs:

- a Linux x86_64 host;
- Rust/cargo when `target/release/zpad` does not exist yet;
- `dpkg-deb` for the `.deb`;
- ImageMagick (`convert` or `magick`) only if `assets/zpad-256.png` needs to
  be regenerated from the SVG;
- optionally `desktop-file-utils` and `shared-mime-info` to refresh the
  desktop and MIME caches after a manual install.

The runtime dependency is the GTK3 stack used by the `rfd` file dialogs;
the `.deb` declares `libgtk-3-0` (or the Ubuntu 24.04+ `libgtk-3-0t64`
transitional package) together with the X11/Wayland libraries the binary
links against.

## Build

From the repository root:

```sh
# Build the release binary first if needed:
cargo build --release -p zpad-app

# Debian package, version read from cargo metadata:
./packaging/build-deb.sh

# Explicit version:
./packaging/build-deb.sh 0.2.0
VERSION=0.2.0 ./packaging/build-deb.sh

# Portable tarball:
./packaging/build-tar.sh
```

Both scripts reuse `target/release/zpad` when it exists and run
`cargo build --locked --release -p zpad-app` when it is missing. The
`--locked` flag keeps packaging from rewriting `Cargo.lock`; run
`cargo update` yourself if the manifest has changed. Outputs are written
to `dist/`.

```sh
dist/zpad_0.1.0_amd64.deb
dist/zpad-0.1.0-linux-x86_64.tar.gz
```

Inspect a package without installing it:

```sh
dpkg-deb --info dist/zpad_0.1.0_amd64.deb
dpkg-deb --contents dist/zpad_0.1.0_amd64.deb
tar -tzf dist/zpad-0.1.0-linux-x86_64.tar.gz
```

## Install

### Debian/Ubuntu package

```sh
sudo dpkg -i dist/zpad_0.1.0_amd64.deb
# If a dependency is missing:
sudo apt-get install -f
```

The package installs:

```text
/usr/bin/zpad
/usr/share/applications/zpad.desktop
/usr/share/icons/hicolor/scalable/apps/zpad.svg
/usr/share/icons/hicolor/256x256/apps/zpad.png
/usr/share/mime/packages/zpad.xml
/usr/share/doc/zpad/copyright
```

The `shared-mime-info` and `desktop-file-utils` dpkg triggers refresh the
MIME and desktop caches automatically after installation.

### Tarball

System-wide install:

```sh
tar -xzf dist/zpad-0.1.0-linux-x86_64.tar.gz
cd zpad-0.1.0
sudo ./install.sh
```

Per-user install (no root):

```sh
tar -xzf dist/zpad-0.1.0-linux-x86_64.tar.gz
cd zpad-0.1.0
PREFIX="$HOME/.local" ./install.sh
```

`install.sh` copies the binary, desktop entry, icons, MIME data and
documentation under `$PREFIX` (default `/usr/local`). It then runs
`update-desktop-database`, `update-mime-database` and, when available,
`gtk-update-icon-cache`. Set `DESTDIR` to stage files without touching the
host caches, for example `DESTDIR=/tmp/zpad-stage ./install.sh`.

## Run

```sh
zpad
zpad path/to/file
zpad path/to/dir
```

ZPad also appears in the desktop application menu as **ZPad**. With the
desktop entry installed, text and source files can be opened through the
desktop's "Open With" dialog, or by launching the entry explicitly:

```sh
gtk-launch zpad path/to/file
```

The desktop entry advertises these MIME types:

```text
text/plain, text/markdown, application/json, application/xml, text/xml,
application/x-ini, application/toml, application/x-yaml, application/yaml,
text/x-csrc, text/x-chdr, text/x-c++src, text/x-c++hdr, text/x-python,
text/x-shellscript, text/x-java, text/javascript, text/css, text/html,
text/x-sql, application/sql, application/x-php, application/x-ruby,
application/x-perl, text/x-go, text/rust
```

ZPad is registered as an available handler but does not become the default
editor automatically. To make it the default for a type (optional):

```sh
xdg-mime default zpad.desktop text/plain
xdg-mime default zpad.desktop text/markdown
```

The shared-mime-info file intentionally declares no globs, so it cannot
override or broaden the system's file-extension detection. The desktop
entry is the handler registration consumed by `update-desktop-database`.

## Application data

ZPad keeps all of its state in its own directory:

```text
~/.config/zpad-rs/
```

This includes settings, session restore state, drafts, snippets, recent
files, search history and the managed image cache. The packages do not
create, read or modify the data directory of the Go ZPad implementation.
Removing ZPad does not remove `~/.config/zpad-rs`; delete it manually if
you also want to discard settings and drafts.

## Uninstall

Debian package:

```sh
sudo dpkg -r zpad
# or, to also remove package-owned configuration (not ~/.config/zpad-rs):
sudo dpkg -P zpad
```

Tarball installed with the default prefix:

```sh
sudo rm -f /usr/local/bin/zpad \
  /usr/local/share/applications/zpad.desktop \
  /usr/local/share/icons/hicolor/scalable/apps/zpad.svg \
  /usr/local/share/icons/hicolor/256x256/apps/zpad.png \
  /usr/local/share/mime/packages/zpad.xml
sudo rm -rf /usr/local/share/doc/zpad
sudo update-desktop-database /usr/local/share/applications || true
sudo update-mime-database /usr/local/share/mime || true
```

For a per-user install, replace `/usr/local` with `$HOME/.local` and drop
`sudo`.

To remove user data as well:

```sh
rm -rf ~/.config/zpad-rs
```

## Regenerating the icon

The SVG is the source of truth. Re-render the PNG with ImageMagick:

```sh
convert -background none assets/zpad.svg -resize 256x256 PNG32:assets/zpad-256.png
# ImageMagick 7:
magick -background none assets/zpad.svg -resize 256x256 PNG32:assets/zpad-256.png
```

`rsvg-convert -w 256 -h 256` is an alternative if ImageMagick lacks SVG
support. The PNG is checked in so packagers do not need an SVG renderer.

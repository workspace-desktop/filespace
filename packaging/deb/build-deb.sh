#!/bin/sh
# Build a Debian/Ubuntu .deb package from a compiled release binary.
# Usage: ./packaging/deb/build-deb.sh <version> <binary> <output-dir> [arch]
set -eu

VERSION="${1:?usage: build-deb.sh <version> <binary> <output-dir> [arch]}"
BIN="${2:?binary path required}"
OUT_DIR="${3:?output directory required}"
ARCH="${4:-$(dpkg --print-architecture 2>/dev/null || echo amd64)}"

# "~" sorts a prerelease (0.1.0-rc.1) before its release; after a "-" it would sort later
DEB_VERSION="$(printf '%s' "$VERSION" | sed -e 's/-/~/' -e 's/-/./g')"

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
PKG="filespace"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

ROOT="$STAGE/${PKG}_${VERSION}_${ARCH}"
mkdir -p "$ROOT/DEBIAN" \
    "$ROOT/usr/bin" \
    "$ROOT/usr/share/applications" \
    "$ROOT/usr/share/icons/hicolor/scalable/apps" \
    "$ROOT/usr/share/metainfo" \
    "$ROOT/usr/share/doc/$PKG"

install -m755 "$BIN" "$ROOT/usr/bin/filespace"
install -m644 "$REPO/packaging/filespace.desktop" "$ROOT/usr/share/applications/filespace.desktop"
install -m644 "$REPO/packaging/filespace.svg" "$ROOT/usr/share/icons/hicolor/scalable/apps/filespace.svg"
install -m644 "$REPO"/packaging/icons/*.svg "$ROOT/usr/share/icons/hicolor/scalable/apps/"
install -m644 "$REPO/packaging/filespace.metainfo.xml" \
    "$ROOT/usr/share/metainfo/org.workspacedesktop.Filespace.metainfo.xml"
install -m644 "$REPO/LICENSE" "$ROOT/usr/share/doc/$PKG/copyright"
"$REPO/scripts/third-party-licenses.py" > "$ROOT/usr/share/doc/$PKG/THIRD-PARTY-LICENSES.txt"
install -m644 "$REPO/README.md" "$ROOT/usr/share/doc/$PKG/README.md"

INSTALLED_KB="$(du -sk "$ROOT/usr" | cut -f1)"

cat > "$ROOT/DEBIAN/control" <<EOF
Package: $PKG
Version: $DEB_VERSION
Section: utils
Priority: optional
Architecture: $ARCH
Installed-Size: $INSTALLED_KB
Maintainer: Silas Vogt <45214305+SilasVogt@users.noreply.github.com>
Homepage: https://github.com/workspace-desktop/filespace
Depends: libc6 (>= 2.35), libgcc-s1, libegl1, libgl1, libwayland-client0, libwayland-egl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0
Recommends: libmpv2, libopenmpt0t64 | libopenmpt0, ffmpeg, poppler-utils, libarchive-tools
Suggests: p7zip-full, zip, unzip, git
Description: Fast, keyboard- and mouse-friendly file manager for Linux
 Filespace is a file manager written in Rust with split panels, tabs,
 GoTo, a command palette, flattened search, batch rename, manual folder
 ordering, and a built-in Inspector for images, audio/video playback,
 trimming and conversion, tracker modules, MIDI, 3D models, fonts,
 archives, and source code.
EOF

mkdir -p "$OUT_DIR"
OUT_DEB="$OUT_DIR/${PKG}_${VERSION}_${ARCH}.deb"
dpkg-deb --root-owner-group --build "$ROOT" "$OUT_DEB"
echo "Built $OUT_DEB"

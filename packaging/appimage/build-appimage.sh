#!/bin/sh
# Build a portable AppImage from a compiled release binary.
# Requires `appimagetool` on PATH (or APPIMAGETOOL=/path/to/appimagetool). It downloads the current
# AppImage runtime without checking it, unless APPIMAGE_RUNTIME=/path/to/runtime is given.
# Usage: ./packaging/appimage/build-appimage.sh <version> <binary> <output-dir> [arch]
set -eu

VERSION="${1:?usage: build-appimage.sh <version> <binary> <output-dir> [arch]}"
BIN="${2:?binary path required}"
OUT_DIR="${3:?output directory required}"
ARCH="${4:-$(uname -m)}"
TOOL="${APPIMAGETOOL:-appimagetool}"

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

APPDIR="$STAGE/Cockpit.AppDir"
mkdir -p "$APPDIR/usr/bin" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
    "$APPDIR/usr/share/metainfo"

install -m755 "$BIN" "$APPDIR/usr/bin/cockpit"
install -m644 "$REPO/packaging/cockpit.desktop" "$APPDIR/cockpit.desktop"
install -m644 "$REPO/packaging/cockpit.desktop" "$APPDIR/usr/share/applications/cockpit.desktop"
install -m644 "$REPO/packaging/cockpit.svg" "$APPDIR/cockpit.svg"
install -m644 "$REPO/packaging/cockpit.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/cockpit.svg"
install -m644 "$REPO"/packaging/icons/*.svg "$APPDIR/usr/share/icons/hicolor/scalable/apps/"
ln -sf cockpit.svg "$APPDIR/.DirIcon"
install -m644 "$REPO/packaging/cockpit.metainfo.xml" \
    "$APPDIR/usr/share/metainfo/io.github.silas_vogt_softwaresystem.Cockpit.metainfo.xml"

cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/cockpit" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

mkdir -p "$OUT_DIR"
OUT_IMG="$OUT_DIR/cockpit-file-manager-${VERSION}-${ARCH}.AppImage"
ARCH="$ARCH" "$TOOL" --no-appstream ${APPIMAGE_RUNTIME:+--runtime-file "$APPIMAGE_RUNTIME"} \
    "$APPDIR" "$OUT_IMG"
echo "Built $OUT_IMG"

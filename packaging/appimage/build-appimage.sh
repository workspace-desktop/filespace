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

APPDIR="$STAGE/Filespace.AppDir"
mkdir -p "$APPDIR/usr/bin" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
    "$APPDIR/usr/share/metainfo" \
    "$APPDIR/usr/share/licenses/filespace"

install -m755 "$BIN" "$APPDIR/usr/bin/filespace"
install -m644 "$REPO/packaging/filespace.desktop" "$APPDIR/filespace.desktop"
install -m644 "$REPO/packaging/filespace.desktop" "$APPDIR/usr/share/applications/filespace.desktop"
install -m644 "$REPO/packaging/filespace.svg" "$APPDIR/filespace.svg"
install -m644 "$REPO/packaging/filespace.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/filespace.svg"
install -m644 "$REPO"/packaging/icons/*.svg "$APPDIR/usr/share/icons/hicolor/scalable/apps/"
ln -sf filespace.svg "$APPDIR/.DirIcon"
install -m644 "$REPO/packaging/filespace.metainfo.xml" \
    "$APPDIR/usr/share/metainfo/org.workspacedesktop.Filespace.metainfo.xml"

install -m644 "$REPO/LICENSE" "$APPDIR/usr/share/licenses/filespace/LICENSE"
"$REPO/scripts/third-party-licenses.py" \
    > "$APPDIR/usr/share/licenses/filespace/THIRD-PARTY-LICENSES.txt"

cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/filespace" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

mkdir -p "$OUT_DIR"
OUT_IMG="$OUT_DIR/filespace-${VERSION}-${ARCH}.AppImage"
ARCH="$ARCH" "$TOOL" --no-appstream ${APPIMAGE_RUNTIME:+--runtime-file "$APPIMAGE_RUNTIME"} \
    "$APPDIR" "$OUT_IMG"
echo "Built $OUT_IMG"

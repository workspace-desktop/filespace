#!/bin/sh
# Build a portable AppImage from a compiled release binary.
# Requires `appimagetool` on PATH (or APPIMAGETOOL=/path/to/appimagetool). It downloads the current
# AppImage runtime without checking it, unless APPIMAGE_RUNTIME=/path/to/runtime is given.
# Usage: ./packaging/appimage/build-appimage.sh <version> <folder with the binary> <output-dir> [arch]
set -eu

VERSION="${1:?usage: build-appimage.sh <version> <folder with the binary> <output-dir> [arch]}"
BIN_DIR="${2:?folder with the binary required}"
OUT_DIR="${3:?output directory required}"
ARCH="${4:-$(uname -m)}"
TOOL="${APPIMAGETOOL:-appimagetool}"

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

APPDIR="$STAGE/Filespace.AppDir"
"$REPO/packaging/stage.sh" "$APPDIR" --bin "$BIN_DIR"
install -m644 "$REPO/packaging/appimage/runtime-license.txt" "$APPDIR/usr/share/licenses/filespace/APPIMAGE-RUNTIME.txt"
install -m644 "$REPO/packaging/filespace.desktop" "$REPO/packaging/filespace.svg" "$APPDIR"
ln -s filespace.svg "$APPDIR/.DirIcon"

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

#!/bin/sh
# Build an RPM package for Fedora / RHEL / openSUSE from a compiled release binary.
# Usage: ./packaging/rpm/build-rpm.sh <version> <binary> <output-dir> [arch]
set -eu

VERSION="${1:?usage: build-rpm.sh <version> <binary> <output-dir> [arch]}"
BIN="${2:?binary path required}"
OUT_DIR="${3:?output directory required}"
ARCH="${4:-$(uname -m)}"

# RPM versions have no "-"; "~" sorts a prerelease (0.1.0-rc.1) before its release
RPM_VERSION="$(printf '%s' "$VERSION" | sed -e 's/-/~/' -e 's/-/./g')"

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
TOP="$(mktemp -d)"
trap 'rm -rf "$TOP"' EXIT

mkdir -p "$TOP/BUILD" "$TOP/RPMS" "$TOP/SOURCES" "$TOP/SPECS" "$TOP/SRPMS"
cp "$BIN" "$TOP/SOURCES/filespace"
cp "$REPO/packaging/filespace.desktop" "$TOP/SOURCES/filespace.desktop"
cp "$REPO/packaging/filespace.svg" "$TOP/SOURCES/filespace.svg"
cp "$REPO"/packaging/icons/*.svg "$TOP/SOURCES/"
cp "$REPO/packaging/filespace.metainfo.xml" "$TOP/SOURCES/filespace.metainfo.xml"
cp "$REPO/LICENSE" "$TOP/SOURCES/LICENSE"
"$REPO/scripts/third-party-licenses.py" > "$TOP/SOURCES/THIRD-PARTY-LICENSES.txt"
cp "$REPO/README.md" "$TOP/SOURCES/README.md"
cp "$REPO/packaging/rpm/filespace.spec" "$TOP/SPECS/filespace.spec"

rpmbuild -bb \
    --define "_topdir $TOP" \
    --define "_version $RPM_VERSION" \
    --target "$ARCH" \
    "$TOP/SPECS/filespace.spec"

mkdir -p "$OUT_DIR"
# (GitHub renames release files with a "~" in their name, which would break SHA256SUMS.txt)
find "$TOP/RPMS" -name '*.rpm' | while read -r rpm; do
    cp -v "$rpm" "$OUT_DIR/$(basename "$rpm" | tr '~' '-')"
done

#!/bin/sh
# Build an RPM package for Fedora / RHEL / openSUSE from a compiled release binary.
# Usage: ./packaging/rpm/build-rpm.sh <version> <binary> <output-dir> [arch]
set -eu

VERSION="${1:?usage: build-rpm.sh <version> <binary> <output-dir> [arch]}"
BIN="${2:?binary path required}"
OUT_DIR="${3:?output directory required}"
ARCH="${4:-$(uname -m)}"

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
TOP="$(mktemp -d)"
trap 'rm -rf "$TOP"' EXIT

mkdir -p "$TOP/BUILD" "$TOP/RPMS" "$TOP/SOURCES" "$TOP/SPECS" "$TOP/SRPMS"
cp "$BIN" "$TOP/SOURCES/cockpit"
cp "$REPO/packaging/cockpit.desktop" "$TOP/SOURCES/cockpit.desktop"
cp "$REPO/packaging/cockpit.svg" "$TOP/SOURCES/cockpit.svg"
cp "$REPO/packaging/cockpit.metainfo.xml" "$TOP/SOURCES/cockpit.metainfo.xml"
cp "$REPO/LICENSE" "$TOP/SOURCES/LICENSE"
cp "$REPO/README.md" "$TOP/SOURCES/README.md"
cp "$REPO/packaging/rpm/cockpit.spec" "$TOP/SPECS/cockpit.spec"

rpmbuild -bb \
    --define "_topdir $TOP" \
    --define "_version $VERSION" \
    --target "$ARCH" \
    "$TOP/SPECS/cockpit.spec"

mkdir -p "$OUT_DIR"
find "$TOP/RPMS" -name '*.rpm' -exec cp -v {} "$OUT_DIR/" \;

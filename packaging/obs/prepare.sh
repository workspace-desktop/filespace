#!/usr/bin/env bash
# Makes the source package for the openSUSE Build Service from the current commit. It
# builds that for every system and signs a repository for each.
#
#   packaging/obs/prepare.sh VERSION OUT_DIR
#
# OUT_DIR gets the folder `filespace` with the recipes of all systems. Each system takes the
# one it knows. Needs cargo, git, python3, zstd and dpkg-dev.
set -euo pipefail
[ $# = 2 ] || { sed -n '5p' "$0" | sed 's/^# *//' >&2; exit 2; }
HERE="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$1"
# The archive holds the commit, the recipes come from the folder. They have to be the same.
CHANGES="$(git -C "$HERE" status --porcelain -- .)"
[ -z "$CHANGES" ] || { echo 'prepare: commit the changes in packaging/ first' >&2; exit 1; }
OUT="$(mkdir -p "$2" && cd "$2" && pwd)"
FILES="$(ls -A "$OUT")"
[ -z "$FILES" ] || { echo "prepare: $OUT is not empty" >&2; exit 1; }

PACKAGE="$OUT/filespace"
ARCHIVE="$("$HERE/source.sh" "$VERSION" "$PACKAGE")"
SUM="$(sha256sum "$ARCHIVE" | cut -d' ' -f1)"
# RPM and pacman allow no hyphen. RPM sorts 1~alpha before 1, and pacman 1alpha.
sed -e "s/@VERSION@/$VERSION/g" -e "s/@RPM_VERSION@/${VERSION//-/\~}/" "$HERE/fedora/filespace.spec" > "$PACKAGE/filespace.spec"
sed -e "s/@VERSION@/$VERSION/g" -e "s/@ARCH_VERSION@/${VERSION//-/}/" -e "s/@SUM@/$SUM/" "$HERE/arch/PKGBUILD" > "$PACKAGE/PKGBUILD"
if grep -n '@[A-Z_]*@' "$PACKAGE/filespace.spec" "$PACKAGE/PKGBUILD" >&2; then
    echo 'prepare: nothing fills in the places above' >&2
    exit 1
fi
"$HERE/debian/source-package.sh" "$VERSION" "$PACKAGE" "$ARCHIVE"
# The linker needs more memory than the smallest computers there have.
cat > "$PACKAGE/_constraints" <<'CONSTRAINTS'
<constraints>
  <hardware>
    <memory><size unit="G">8</size></memory>
    <disk><size unit="G">12</size></disk>
    <processors>4</processors>
  </hardware>
</constraints>
CONSTRAINTS

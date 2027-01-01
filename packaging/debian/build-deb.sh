#!/usr/bin/env bash
# Builds a .deb from a release binary that was built on the oldest Debian or Ubuntu it
# should run on. The version of the C library comes from dpkg-shlibdeps.
#
#   packaging/debian/build-deb.sh VERSION OUT_DIR [--bin DIR]
set -euo pipefail
umask 022
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
VERSION="${1:?version}"; OUT="$(mkdir -p "${2:?output folder}" && cd "$2" && pwd)"; shift 2
# dpkg sorts 1~alpha before 1, and would take what follows a hyphen for a revision.
VERSION="${VERSION/-/\~}"
WORK="$(mktemp -d)"; trap 'rm -rf "$WORK"' EXIT
PKG="$WORK/pkg"; ARCH="$(dpkg --print-architecture)"

"$ROOT/packaging/stage.sh" "$PKG" "$@"
# Debian keeps licence texts in the package's own documentation folder.
mkdir -p "$PKG/usr/share/doc"
mv "$PKG/usr/share/licenses/filespace" "$PKG/usr/share/doc/"
rmdir "$PKG/usr/share/licenses"
# (the text of the GPL doesn't say whose program it is for)
{ printf 'Filespace, https://github.com/workspace-desktop/filespace\nCopyright 2026 Silas Vogt\nLicense: GPL-3.0-only\n\n'
  cat "$PKG/usr/share/doc/filespace/LICENSE"; } > "$PKG/usr/share/doc/filespace/copyright"
rm "$PKG/usr/share/doc/filespace/LICENSE"

mkdir -p "$WORK/debian" "$PKG/DEBIAN"
printf 'Source: filespace\n\nPackage: filespace\nArchitecture: any\n' > "$WORK/debian/control"
LIBS="$(cd "$WORK" && dpkg-shlibdeps -O "$PKG/usr/bin/filespace" | sed -n 's/^shlibs:Depends=//p')"
[ -n "$LIBS" ] || { echo 'build-deb: dpkg-shlibdeps found no libraries' >&2; exit 1; }
# (for `dpkg --verify`)
(cd "$PKG" && find usr -type f -print0 | LC_ALL=C sort -z | xargs -0 md5sum) > "$PKG/DEBIAN/md5sums"
# The program loads the libraries for windows itself, so dpkg-shlibdeps doesn't find them.
cat > "$PKG/DEBIAN/control" <<CONTROL
Package: filespace
Version: $VERSION
Architecture: $ARCH
Maintainer: Silas Vogt <45214305+SilasVogt@users.noreply.github.com>
Section: utils
Priority: optional
Homepage: https://github.com/workspace-desktop/filespace
Installed-Size: $(du -ks "$PKG/usr" | cut -f1)
Depends: $LIBS, hicolor-icon-theme, libegl1, libgl1, libwayland-client0, libwayland-egl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0
Recommends: ffmpeg, libarchive-tools, libmpv2, libopenmpt0t64 | libopenmpt0, poppler-utils, 7zip | p7zip-full
Suggests: git, unzip, zip
Description: File manager with split panels, tabs and an Inspector for every file
 Filespace shows folders in split panels and tabs, finds files and commands by a few
 letters, and renames many files at once. Its Inspector shows pictures, videos, music,
 3D models, fonts, PDFs, archives and code without another program.
CONTROL
# (xz: Ubuntu's own dpkg-deb would use zstd, which many tools for .deb files can't read)
dpkg-deb --root-owner-group -Zxz --build "$PKG" "$OUT/filespace_${VERSION}_$ARCH.deb"

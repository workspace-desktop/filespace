#!/usr/bin/env bash
# Makes a Debian source package (.dsc and .tar.xz) with every crate in it, for a build
# service that compiles without network access.
#
#   packaging/debian/source-package.sh VERSION OUT_DIR [ARCHIVE]
#
# ARCHIVE is the one from packaging/source.sh. Without it, it is made from the current commit.
# Needs dpkg-dev and zstd.
set -euo pipefail
umask 022
[ $# = 2 ] || [ $# = 3 ] || { sed -n '5p' "$0" | sed 's/^# *//' >&2; exit 2; }
HERE="$(cd "$(dirname "$0")" && pwd)"
VERSION="$1"; ARCHIVE="${3:+$(realpath "$3")}"
OUT="$(mkdir -p "$2" && cd "$2" && pwd)"
WORK="$(mktemp -d "$OUT/.debian.XXXXXX")"; trap 'rm -rf -- "$WORK"' EXIT
ARCHIVE="${ARCHIVE:-$("$HERE/../source.sh" "$VERSION" "$WORK/archive")}"
# The same order as in build-deb.sh: 1~alpha is before 1.
DEB_VERSION="${VERSION/-/\~}"
HOMEPAGE=https://github.com/workspace-desktop/filespace
MAINTAINER='Silas Vogt <45214305+SilasVogt@users.noreply.github.com>'

TREE="$WORK/filespace-$DEB_VERSION"; mkdir "$TREE" "$TREE/debian" "$TREE/debian/source"
tar --zstd -C "$TREE" --strip-components=1 --no-same-owner -xf "$ARCHIVE"
# (an ARCHIVE can be one of another version)
"$TREE/packaging/version.sh" "$VERSION"
echo '3.0 (native)' > "$TREE/debian/source/format"
# Without this dpkg-source leaves out .gitignore and the like, and cargo then refuses the crate.
echo 'tar-ignore = "nothing-is-left-out"' > "$TREE/debian/source/options"
# (The Rust of Ubuntu 26.04 and Debian 13 itself is older than Filespace needs. Ubuntu's updates have newer
# ones beside that. Debian has rustc-web and cargo-web, which count as rustc and cargo of that version.)
cat > "$TREE/debian/control" <<CONTROL
Source: filespace
Section: utils
Priority: optional
Maintainer: $MAINTAINER
Homepage: $HOMEPAGE
Standards-Version: 4.7.2
Rules-Requires-Root: no
Build-Depends: cargo-1.97 | cargo (>= 1.95), rustc-1.97 | rustc (>= 1.95), gcc, libc6-dev

Package: filespace
Architecture: amd64 arm64
Description: File manager with split panels, tabs and an Inspector for every file
 The full description and the dependencies come from the build script.
CONTROL
# Every file in the archive has the time of its commit.
TIME="$(stat -c %Y "$TREE/README.md")"
cat > "$TREE/debian/changelog" <<CHANGELOG
filespace ($DEB_VERSION) unstable; urgency=medium

  * See $HOMEPAGE/releases

 -- $MAINTAINER  $(LC_ALL=C date -u -R -d "@$TIME")
CHANGELOG
# build-deb.sh makes the whole .deb itself, so debhelper has nothing to do here.
cat > "$TREE/debian/rules" <<RULES
#!/usr/bin/make -f
ARCH := \$(shell dpkg-architecture -qDEB_HOST_ARCH)
export PATH := /usr/lib/rust-1.97/bin:\$(PATH)
export CARGO_HOME := \$(CURDIR)/target/home
export CARGO_TARGET_DIR := \$(CURDIR)/target

build build-arch:
	cargo build --release --locked --offline --bin filespace
	touch build

binary binary-arch: build
	packaging/debian/build-deb.sh $VERSION .. --bin target/release
	dpkg-distaddfile filespace_${DEB_VERSION}_\$(ARCH).deb utils optional

clean:
	rm -rf build target

build-indep binary-indep:

.PHONY: binary binary-arch build-arch build-indep binary-indep clean
RULES
chmod 755 "$TREE/debian/rules"
cd "$WORK"
SOURCE_DATE_EPOCH="$TIME" dpkg-source -Zxz -z6 -b "$TREE" >&2
mv "$WORK/filespace_$DEB_VERSION".{dsc,tar.xz} "$OUT/"
echo "$OUT/filespace_$DEB_VERSION.dsc"

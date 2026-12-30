#!/usr/bin/env bash
# Lays out a built Filespace under DESTDIR the way a distribution package installs it.
# Every package recipe in this folder calls it, so they all ship the same files.
#
#   packaging/stage.sh DESTDIR [--prefix DIR] [--bin DIR]
#
# --prefix is what takes the place of /usr, for a system that keeps programs elsewhere.
# --bin names the folder with the release binary. Without it, that is target/release, or
# $CARGO_TARGET_DIR/release when that is set.
set -euo pipefail
umask 022
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
usage() { sed -n '5p' "$0" | sed 's/^# *//' >&2; exit 2; }
DEST="${1:-}"; [ -n "$DEST" ] && [ "${DEST#-}" = "$DEST" ] || usage
shift
PREFIX=/usr
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release"
while [ $# -gt 0 ]; do
    [ $# -ge 2 ] || usage
    case "$1" in
        --prefix) PREFIX="${2%/}" ;;
        --bin) BIN="$2" ;;
        *) usage ;;
    esac
    shift 2
done
case "$PREFIX" in /?*) ;; *) usage ;; esac
[ -x "$BIN/filespace" ] || { echo "stage: no release build of filespace in $BIN" >&2; exit 1; }

SHARE="$PREFIX/share"
put() { install -D -m"$1" "$2" "$DEST$3"; }
put 755 "$BIN/filespace" "$PREFIX/bin/filespace"
put 644 "$ROOT/packaging/filespace.desktop" "$SHARE/applications/filespace.desktop"
put 644 "$ROOT/packaging/filespace.metainfo.xml" "$SHARE/metainfo/org.workspacedesktop.Filespace.metainfo.xml"
for icon in "$ROOT"/packaging/filespace.svg "$ROOT"/packaging/icons/*.svg; do
    put 644 "$icon" "$SHARE/icons/hicolor/scalable/apps/${icon##*/}"
done
put 644 "$ROOT/LICENSE" "$SHARE/licenses/filespace/LICENSE"
# The archive of source.sh has them already, as a build service has nothing to make them with.
# (In a repository, such a file can be an old one.)
if [ -f "$ROOT/THIRD-PARTY-LICENSES.txt" ] && [ ! -e "$ROOT/.git" ]; then
    put 644 "$ROOT/THIRD-PARTY-LICENSES.txt" "$SHARE/licenses/filespace/THIRD-PARTY-LICENSES.txt"
else
    "$ROOT/scripts/third-party-licenses.py" > "$DEST$SHARE/licenses/filespace/THIRD-PARTY-LICENSES.txt"
fi

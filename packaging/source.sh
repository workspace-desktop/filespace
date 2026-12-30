#!/usr/bin/env bash
# Makes the source archive for all recipes from the current commit. It holds every crate
# too, because build services compile without network access.
#
#   packaging/source.sh VERSION OUT_DIR
#
# Needs cargo, git, python3 and zstd.
set -euo pipefail
umask 022
[ $# = 2 ] || { sed -n '5p' "$0" | sed 's/^# *//' >&2; exit 2; }
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NAME="filespace-v$1"
OUT="$(mkdir -p "$2" && cd "$2" && pwd)"
WORK="$(mktemp -d "$OUT/.source.XXXXXX")"
trap 'rm -rf -- "$WORK"' EXIT
TIME="$(git -C "$ROOT" show -s --format=%ct HEAD)"
git -C "$ROOT" archive --prefix="$NAME/" HEAD | tar -C "$WORK" -xf -
cd "$WORK/$NAME"
packaging/version.sh "$1"
# (`vendor` has the two crates with our own fixes)
mkdir .cargo
cargo vendor --locked --versioned-dirs crates > .cargo/config.toml 2> "$WORK/vendor.log" || { cat "$WORK/vendor.log" >&2; exit 1; }
CARGO_NET_OFFLINE=true scripts/third-party-licenses.py > THIRD-PARTY-LICENSES.txt
# The same commit gives the same archive.
tar -C "$WORK" --sort=name --mtime="@$TIME" --owner=0 --group=0 --numeric-owner -cf - "$NAME" \
    | zstd -q -T0 -10 -f -o "$OUT/$NAME.tar.zst"
echo "$OUT/$NAME.tar.zst"

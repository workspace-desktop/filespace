#!/usr/bin/env bash
# Checks that VERSION is one like 1-alpha, 1-beta.2, 1 or 1.1, and that it is the one in
# Cargo.toml. For cargo, 1-alpha.2 is 1.0.0-alpha.2, and 1.1 is 1.1.0.
#
#   packaging/version.sh VERSION
set -euo pipefail
[ $# = 1 ] || { sed -n '5p' "$0" | sed 's/^# *//' >&2; exit 2; }
[[ "$1" =~ ^([1-9][0-9]*)(\.[1-9][0-9]*)?(-(alpha|beta)(\.[1-9][0-9]*)?)?$ ]] || {
    echo "$1 is no version like 1-alpha, 1-beta.2, 1 or 1.1" >&2; exit 2; }
CARGO_VERSION="${BASH_REMATCH[1]}${BASH_REMATCH[2]:-.0}.0${BASH_REMATCH[3]}"
grep -qFx "version = \"$CARGO_VERSION\"" "$(dirname "$0")/../Cargo.toml" || {
    echo "Cargo.toml has another version than $CARGO_VERSION" >&2; exit 1; }

#!/bin/sh
# Capture one screenshot of the release build against the synthetic demo home.
# usage: shot.sh NAME START_DIR COMMANDS   (START_DIR relative to /home/demo)
# Runs in a private user+mount namespace with the demo home bind-mounted at /home,
# so screenshots show /home/demo and never the real home directory.
set -eu
BIN="$(cd "$(dirname "$0")/../.." && pwd)/target/release/filespace"
mkdir -p /tmp/filespace-demo/bin /tmp/filespace-demo/shots
cp "$BIN" /tmp/filespace-demo/bin/filespace
rm -f /tmp/filespace-demo/cfg/filespace/session.json* /tmp/filespace-demo/cfg/filespace/config.json*
exec unshare -rm sh -c '
mount --bind /tmp/filespace-demo/home /home || exit 1
cd /home/demo
env HOME=/home/demo XDG_CONFIG_HOME=/tmp/filespace-demo/cfg XDG_DATA_HOME=/home/demo/.local/share XDG_CACHE_HOME=/tmp/filespace-demo/cache XDG_STATE_HOME=/tmp/filespace-demo/state \
  FILESPACE_COMMANDS="$3" FILESPACE_SCREENSHOT=/tmp/filespace-demo/shots/$1.png FILESPACE_EXIT=1 \
  timeout 90 /tmp/filespace-demo/bin/filespace "/home/demo/$2"
' sh "$1" "$2" "$3"

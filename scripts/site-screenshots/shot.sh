#!/bin/sh
# Capture one screenshot of the release build against the synthetic demo home.
# usage: shot.sh NAME START_DIR COMMANDS   (START_DIR relative to /home/demo)
# Runs in a private user+mount namespace with the demo home bind-mounted at /home,
# so screenshots show /home/demo and never the real home directory.
set -eu
BIN="$(cd "$(dirname "$0")/../.." && pwd)/target/release/cockpit"
mkdir -p /tmp/cockpit-demo/bin /tmp/cockpit-demo/shots
cp "$BIN" /tmp/cockpit-demo/bin/cockpit
rm -f /tmp/cockpit-demo/cfg/cockpit/session.json* /tmp/cockpit-demo/cfg/cockpit/config.json*
exec unshare -rm sh -c '
mount --bind /tmp/cockpit-demo/home /home || exit 1
cd /home/demo
env HOME=/home/demo XDG_CONFIG_HOME=/tmp/cockpit-demo/cfg XDG_DATA_HOME=/home/demo/.local/share XDG_CACHE_HOME=/tmp/cockpit-demo/cache XDG_STATE_HOME=/tmp/cockpit-demo/state \
  COCKPIT_COMMANDS="$3" COCKPIT_SCREENSHOT=/tmp/cockpit-demo/shots/$1.png COCKPIT_EXIT=1 \
  timeout 90 /tmp/cockpit-demo/bin/cockpit "/home/demo/$2"
' sh "$1" "$2" "$3"

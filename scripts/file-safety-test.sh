#!/usr/bin/env bash
# Random copies, moves, renames, deletions and undos on throwaway drives, checking after each that
# no file content was lost, cut off or changed by mistake.
#
#   scripts/file-safety-test.sh [seconds] [folder] [first seed]
#
# The folder (default: a new one in /tmp) decides which file system "home" is on. The other drives
# are in memory: a normal one, one without a usable Trash, a small one that fills up, a read-only
# one, and one mounted inside a folder. They exist only in a private mount namespace, so nothing
# is mounted on the computer itself and no special rights are needed. DRIVE=folder uses a new folder
# in that one, on a stick or a network drive for example, in place of the normal drive in memory.
# With KILL=1 the test is killed again and again at random moments, and checked at each new start.
set -eu
cd "$(dirname "$0")/.."
seconds=${1:-60}
base=$(realpath -m "${2:-$(mktemp -d)}")
seed=${3:-1}
root=$(mkdir -p "$base" && mktemp -d "$base/filespace-file-test.XXXXXX")
bin=${FILESPACE_TEST_BINARY:-$(cargo test --locked --bin filespace --no-run --message-format=json 2>/dev/null |
  sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)}
[ -x "$bin" ] || { echo "the test program could not be built" >&2; exit 1; }
touch "$root/.filespace-file-safety-test"
drive=${DRIVE:+$(mktemp -d "$(realpath "$DRIVE")/filespace-file-test.XXXXXX")}
mkdir -p "$root/home/.local/share" "$root/home/work/mounted" "$root"/{usb,locked,small,readonly}
echo "folder: $root $drive"

export ROOT=$root USB=$drive BIN=$bin SECONDS_TO_RUN=$seconds SEED=$seed USER_ID=$(id -u) GROUP_ID=$(id -g)
export FILESPACE_FILE_TEST=$root XDG_DATA_HOME=$root/home/.local/share HOME=$root/home
unshare --user --map-root-user --mount bash -euc '
  for d in usb locked readonly; do mount -t tmpfs -o size=200m none "$ROOT/$d"; done
  chmod 777 "$ROOT/usb"
  [ -z "$USB" ] || mount --bind "$USB" "$ROOT/usb"
  mount -t tmpfs -o size=1500k none "$ROOT/small"
  mount -t tmpfs -o size=50m none "$ROOT/home/work/mounted"
  mkdir "$ROOT/locked/work" "$ROOT/readonly/work" "$ROOT/readonly/work/folder"
  echo "read only" > "$ROOT/readonly/work/folder/file"
  chmod 777 "$ROOT/small" "$ROOT/locked/work" "$ROOT/home/work/mounted"
  chmod 555 "$ROOT/locked"
  mount -o remount,bind,ro "$ROOT/readonly"
  # back to an ordinary user, for whom permissions count
  exec unshare --user --map-user="$USER_ID" --map-group="$GROUP_ID" bash -euc "
    run() { \"\$BIN\" --ignored --exact fs::ops::tests::random::random_operations_lose_nothing --nocapture; }
    if [ -z \"\${KILL:-}\" ]; then
      FILESPACE_FILE_TEST_SECONDS=\$SECONDS_TO_RUN FILESPACE_FILE_TEST_SEED=\$SEED run
      exit
    fi
    export FILESPACE_FILE_TEST_KILL=1 FILESPACE_FILE_TEST_SECONDS=1000
    end=\$((SECONDS + SECONDS_TO_RUN)) kills=0
    while [ \$SECONDS -lt \$end ]; do
      status=0
      { FILESPACE_FILE_TEST_SEED=\$SEED timeout -s KILL 0.\$((RANDOM % 9))\$((RANDOM % 10))5 \
        \"\$BIN\" --ignored --exact fs::ops::tests::random::random_operations_lose_nothing --nocapture \
        > \"\$ROOT/log\" 2>&1 || status=\$?; } 2> /dev/null
      [ \$status = 137 ] || { cat \"\$ROOT/log\"; exit 1; }
      grep \"only under a temporary name\" \"\$ROOT/log\" || true
      SEED=\$((SEED + 1)) kills=\$((kills + 1))
    done
    FILESPACE_FILE_TEST_SECONDS=0 run > \"\$ROOT/log\" 2>&1 || { cat \"\$ROOT/log\"; exit 1; } # (checks the last one)
    echo \"killed \$kills times, nothing lost\"
  "
'

#!/bin/sh
# Install a .desktop launcher that starts the program by its full path.
#   install-launcher.sh <launcher.desktop> <name in its Exec lines> <program path> <destination>
set -eu
install -Dm644 "$1" "$4"
case "$3" in
    *[!A-Za-z0-9/._-]*)
        # Exec rules: the path goes in double quotes, where \ " ` $ need a backslash. Each of those
        # backslashes is doubled again because the value itself is an escaped string; % becomes %%.
        EXEC_PATH="\"$(printf '%s' "$3" | sed -e 's/[\]/\\\\\\\\/g' -e 's/["`$]/\\\\&/g' -e 's/%/%%/g')\""
        ;;
    # Quotes only where they are needed: xdg-open and xdg-mime skip a launcher that has some.
    *) EXEC_PATH="$3" ;;
esac
export EXEC_PATH
EXEC_NAME="$2" awk '
    index($0, "Exec=" ENVIRON["EXEC_NAME"]) == 1 {
        $0 = "Exec=" ENVIRON["EXEC_PATH"] substr($0, length("Exec=" ENVIRON["EXEC_NAME"]) + 1)
    }
    { print }' "$1" > "$4"

#!/bin/sh
# Build the primary egui Cockpit application in release mode and install it.
#   ./packaging/install.sh            install to ~/.local for the current user
#   ./packaging/install.sh --system   install to /usr/local with sudo (needed for Open as Root,
#                                     which refuses a binary the user can change)
#   ./packaging/install.sh --default  also make Cockpit the default folder handler
set -eu
cd "$(dirname "$0")/.."
system=0 default=0
for arg in "$@"; do
    case "$arg" in
        --system) system=1 ;;
        --default) default=1 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done
# always build as the user: a root-owned target/ would break later builds
cargo build --release --bin cockpit
if [ "$system" = 1 ]; then
    PREFIX=/usr/local
    # target/ is the user's: pin the build's hash before sudo prompts, install under a temporary
    # name, and put it in place only if the root-owned copy is what was built (a program running
    # as the user could swap the file while sudo waits for the password)
    built=$(sha256sum target/release/cockpit | cut -d' ' -f1)
    sudo install -Dm755 target/release/cockpit "$PREFIX/bin/.cockpit.new"
    if [ "$(sha256sum "$PREFIX/bin/.cockpit.new" | cut -d' ' -f1)" != "$built" ]; then
        sudo rm -f "$PREFIX/bin/.cockpit.new"
        echo "target/release/cockpit changed while installing; nothing was installed" >&2
        exit 1
    fi
    sudo mv -f "$PREFIX/bin/.cockpit.new" "$PREFIX/bin/cockpit"
    sudo install -Dm644 packaging/cockpit.desktop "$PREFIX/share/applications/cockpit.desktop"
    command -v update-desktop-database >/dev/null && sudo update-desktop-database "$PREFIX/share/applications" || true
    if [ -e "$HOME/.local/bin/cockpit" ]; then
        echo "Note: $HOME/.local/bin/cockpit still exists and may be started instead; remove it (and"
        echo "      ~/.local/share/applications/cockpit.desktop) so Open as Root can be used."
    fi
else
    PREFIX="${PREFIX:-$HOME/.local}"
    install -Dm755 target/release/cockpit "$PREFIX/bin/cockpit"
    install -Dm644 packaging/cockpit.desktop "$PREFIX/share/applications/cockpit.desktop"
    command -v update-desktop-database >/dev/null && update-desktop-database "$PREFIX/share/applications" || true
fi
if [ "$default" = 1 ]; then
    xdg-mime default cockpit.desktop inode/directory
    echo "Cockpit is now the default handler for folders."
fi
echo "Installed to $PREFIX/bin/cockpit"

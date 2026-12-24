#!/bin/sh
# Build the primary egui Filespace application in release mode and install it for the current user.
#   ./packaging/install.sh            install to ~/.local
#   ./packaging/install.sh --default  also make Filespace the default folder handler
set -eu
cd "$(dirname "$0")/.."
cargo build --release --bin filespace
PREFIX="${PREFIX:-$HOME/.local}"
install -Dm755 target/release/filespace "$PREFIX/bin/filespace"
install -Dm644 packaging/filespace.desktop "$PREFIX/share/applications/filespace.desktop"
install -Dm644 packaging/filespace.svg "$PREFIX/share/icons/hicolor/scalable/apps/filespace.svg"
install -m644 packaging/icons/*.svg "$PREFIX/share/icons/hicolor/scalable/apps/"
install -Dm644 packaging/filespace.metainfo.xml \
    "$PREFIX/share/metainfo/org.workspacedesktop.Filespace.metainfo.xml"
case "$PREFIX" in
    /usr|/usr/local) ;;
    *)
        ./packaging/install-launcher.sh packaging/filespace.desktop filespace \
            "$PREFIX/bin/filespace" "$PREFIX/share/applications/filespace.desktop"
        ;;
esac
command -v update-desktop-database >/dev/null && update-desktop-database "$PREFIX/share/applications" || true
# (Only one that is there already. Nobody would keep a new one up to date, and it would hide the icons
# that other programs add later.)
if [ -f "$PREFIX/share/icons/hicolor/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" 2>/dev/null || true
fi
if [ "${1:-}" = "--default" ]; then
    xdg-mime default filespace.desktop inode/directory
    echo "Filespace is now the default handler for folders."
fi
echo "Installed to $PREFIX/bin/filespace"

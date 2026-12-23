#!/bin/sh
# Build the primary egui Cockpit application in release mode and install it for the current user.
#   ./packaging/install.sh            install to ~/.local
#   ./packaging/install.sh --default  also make Cockpit the default folder handler
set -eu
cd "$(dirname "$0")/.."
cargo build --release --bin cockpit
PREFIX="${PREFIX:-$HOME/.local}"
install -Dm755 target/release/cockpit "$PREFIX/bin/cockpit"
install -Dm644 packaging/cockpit.desktop "$PREFIX/share/applications/cockpit.desktop"
install -Dm644 packaging/cockpit.svg "$PREFIX/share/icons/hicolor/scalable/apps/cockpit.svg"
install -m644 packaging/icons/*.svg "$PREFIX/share/icons/hicolor/scalable/apps/"
install -Dm644 packaging/cockpit.metainfo.xml \
    "$PREFIX/share/metainfo/io.github.silas_vogt_softwaresystem.Cockpit.metainfo.xml"
case "$PREFIX" in
    /usr|/usr/local) ;;
    *)
        ./packaging/install-launcher.sh packaging/cockpit.desktop cockpit \
            "$PREFIX/bin/cockpit" "$PREFIX/share/applications/cockpit.desktop"
        ;;
esac
command -v update-desktop-database >/dev/null && update-desktop-database "$PREFIX/share/applications" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" 2>/dev/null || true
if [ "${1:-}" = "--default" ]; then
    xdg-mime default cockpit.desktop inode/directory
    echo "Cockpit is now the default handler for folders."
fi
echo "Installed to $PREFIX/bin/cockpit"

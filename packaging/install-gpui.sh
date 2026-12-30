#!/bin/sh
# Install the experimental GPUI edition alongside the primary egui edition.
set -eu
cd "$(dirname "$0")/.."
cargo build --release --features gpui-ui --bin filespace-gpui
PREFIX="${PREFIX:-$HOME/.local}"
install -Dm755 target/release/filespace-gpui "$PREFIX/bin/filespace-gpui"
install -Dm644 packaging/filespace-gpui.desktop "$PREFIX/share/applications/filespace-gpui.desktop"
case "$PREFIX" in
    /usr|/usr/local) ;;
    *)
        ./packaging/install-launcher.sh packaging/filespace-gpui.desktop filespace-gpui \
            "$PREFIX/bin/filespace-gpui" "$PREFIX/share/applications/filespace-gpui.desktop"
        ;;
esac
command -v update-desktop-database >/dev/null && update-desktop-database "$PREFIX/share/applications" || true
echo "Installed experimental GPUI edition to $PREFIX/bin/filespace-gpui"

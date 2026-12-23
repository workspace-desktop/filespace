#!/bin/sh
# Install the experimental GPUI edition alongside the primary egui edition.
set -eu
cd "$(dirname "$0")/.."
cargo build --release --features gpui-ui --bin cockpit-gpui
PREFIX="${PREFIX:-$HOME/.local}"
install -Dm755 target/release/cockpit-gpui "$PREFIX/bin/cockpit-gpui"
install -Dm644 packaging/cockpit-gpui.desktop "$PREFIX/share/applications/cockpit-gpui.desktop"
case "$PREFIX" in
    /usr|/usr/local) ;;
    *)
        ./packaging/install-launcher.sh packaging/cockpit-gpui.desktop cockpit-gpui \
            "$PREFIX/bin/cockpit-gpui" "$PREFIX/share/applications/cockpit-gpui.desktop"
        ;;
esac
command -v update-desktop-database >/dev/null && update-desktop-database "$PREFIX/share/applications" || true
echo "Installed experimental GPUI edition to $PREFIX/bin/cockpit-gpui"

#!/bin/sh
# Install a built Aura tarball into the current user's ~/.local tree.
#
#   ./install.sh
#   PREFIX=/usr/local ./install.sh      # system-wide, usually with sudo
#
# The uninstaller is `rm -rf` of the three paths this script prints, plus the
# settings folder. Takes and exports live in ~/Documents and are never touched.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
prefix=${PREFIX:-$HOME/.local}

bin_dir="$prefix/bin"
app_dir="$prefix/share/applications"
icon_scalable="$prefix/share/icons/hicolor/scalable/apps"
icon_png="$prefix/share/icons/hicolor/512x512/apps"

mkdir -p "$bin_dir" "$app_dir" "$icon_scalable" "$icon_png"

install -m 0755 "$here/aura-app" "$bin_dir/aura-app"
install -m 0755 "$here/aura" "$bin_dir/aura"
install -m 0644 "$here/aura.desktop" "$app_dir/aura.desktop"
install -m 0644 "$here/aura.svg" "$icon_scalable/aura.svg"
install -m 0644 "$here/aura.png" "$icon_png/aura.png"

# Refresh caches when the tools exist; missing ones are not an error.
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$app_dir" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -f -t "$prefix/share/icons/hicolor" || true

echo "Installed Aura:"
echo "  $bin_dir/aura"
echo "  $app_dir/aura.desktop"
echo "  $icon_scalable/aura.svg"
echo "  $icon_png/aura.png"
echo
echo "Make sure $bin_dir is on PATH, then run: aura"

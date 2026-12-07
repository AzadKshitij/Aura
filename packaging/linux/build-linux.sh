#!/bin/sh
# Build Aura for Linux from this repository, then assemble a relocatable tarball.
#
# Run inside Linux (WSL Debian, or any Debian/Ubuntu host) from the repo root:
#   packaging/linux/build-linux.sh
#
# One-time system packages (Debian/Ubuntu), as root:
#   apt-get install -y build-essential pkg-config cmake git curl ca-certificates \
#     libasound2-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
#     libx11-xcb-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev \
#     libxcb-xfixes0-dev libfontconfig1-dev libfreetype-dev libxcursor-dev \
#     libxrandr-dev libxi-dev libegl1-mesa-dev libvulkan-dev mesa-vulkan-drivers
#
# Output: packaging/dist/aura-<version>-linux-x86_64.tar.gz
set -eu

# rustup installs cargo here; keep the script usable from a non-login shell.
PATH="$HOME/.cargo/bin:$PATH"
export PATH

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$root"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
: "${version:=0.0.1}"
arch=$(uname -m)
case "$arch" in
    x86_64|aarch64) ;;
    *) echo "unsupported architecture: $arch" >&2; exit 1 ;;
esac

# Build. Keep the target directory off /mnt/c when running under WSL: linking on
# the 9p mount is several times slower than on the Linux filesystem.
if [ -d /mnt/c ] && [ -z "${CARGO_TARGET_DIR:-}" ]; then
    export CARGO_TARGET_DIR="$HOME/.cache/aura-target"
fi
cargo build --release -p aura-app

bin="${CARGO_TARGET_DIR:-target}/release/aura-app"
[ -x "$bin" ] || { echo "missing binary: $bin" >&2; exit 1; }

name="aura-$version-linux-$arch"
stage="$root/packaging/dist/$name"
rm -rf "$stage"
mkdir -p "$stage"
cp "$bin" "$stage/aura-app"
cp packaging/linux/aura "$stage/aura"
cp packaging/linux/aura.desktop "$stage/aura.desktop"
cp packaging/linux/install.sh "$stage/install.sh"
cp packaging/icons/aura.svg "$stage/aura.svg"
cp packaging/icons/aura.png "$stage/aura.png"
chmod +x "$stage/aura-app" "$stage/aura" "$stage/install.sh"

tar -C "$root/packaging/dist" -czf "$root/packaging/dist/$name.tar.gz" "$name"
echo "wrote packaging/dist/$name.tar.gz"

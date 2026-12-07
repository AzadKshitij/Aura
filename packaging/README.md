# Packaging

Build artifacts: `packaging/dist/`.

## Windows

1. `cargo build --release -p aura-app` (once; the Rune/wgpu stack is a long first build).
2. `makensis /DVERSION=0.0.1 packaging\windows\aura.nsi`, or just
   `pwsh -File packaging\build-windows.ps1`.

Output: `packaging\dist\Aura-<version>-setup.exe`, a per-user installer (no admin prompt)
that installs to `%LOCALAPPDATA%\Programs\Aura`, adds Start Menu and optional Desktop
shortcuts, registers an uninstaller in Add/Remove Programs, and can associate `.aura`
project files. It leaves `%APPDATA%\Aura` (settings, imports) and `Documents\Aura Recordings`
alone on uninstall.

`makensis` comes from `scoop install nsis`.

## Linux

Build inside Linux (WSL Debian works), from the repository root:

```sh
packaging/linux/build-linux.sh
```

The script builds `aura-app` with a target directory on the Linux filesystem when run under
WSL, then writes `packaging/dist/aura-<version>-linux-<arch>.tar.gz`. The archive holds:

- `aura-app` — the binary
- `aura` — a launcher that routes `.aura` projects and audio files to the right flag
- `aura.desktop`, `aura.svg`, `aura.png` — desktop entry and icons
- `install.sh` — copies everything into `~/.local` (or `PREFIX=/usr/local`)

System packages needed to build (Debian/Ubuntu):

```sh
apt-get install -y build-essential pkg-config cmake git curl ca-certificates \
  libasound2-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libx11-xcb-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev \
  libxcb-xfixes0-dev libfontconfig1-dev libfreetype-dev libxcursor-dev \
  libxrandr-dev libxi-dev libegl1-mesa-dev libvulkan-dev mesa-vulkan-drivers
```

## Icons

`python packaging/make_icons.py` regenerates `crates/aura-app/assets/aura.ico` (embedded in
the executable and used by the installer) and `packaging/icons/aura.{png,svg}`.

## Optional external denoiser

The DeepFilterNet CLI is not bundled. The app looks for `deep-filter.exe` in a `tools\`
folder beside `Aura.exe` and downloads it on demand from the Cleanup model list. The
installer creates an empty `tools\` directory.

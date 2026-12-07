# Getting started with Aura

The short version: install Aura, record a take, clean it up, export it.
This guide takes you through each step. For building from source, see
[Build from source](#build-from-source) below.

## 1. Install

**Windows** — download `Aura-<version>-setup.exe` from
[Releases](../../releases) and run it. No admin prompt; it installs for your
user account and adds Start Menu (and optional Desktop) shortcuts. You can
also tick **“.aura project files”** to open Aura projects from Explorer.

**Linux** — download `aura-<version>-linux-x86_64.tar.gz`, extract it, and run
the installer inside:

```sh
tar xzf aura-0.0.1-linux-x86_64.tar.gz
cd aura-0.0.1-linux-x86_64
./install.sh
aura
```

`install.sh` copies the app into `~/.local` and adds a desktop entry. Use
`PREFIX=/usr/local ./install.sh` (with sudo) to install system-wide instead.

**Updating:** run the newer installer/setup over your existing install. It
upgrades in place — projects, settings, imports and downloaded cleanup models
are kept.

## 2. Record your first take

1. Launch Aura. It opens on the **Record** screen.
2. Check the input level meter shows your microphone before you start.
3. Press **Record**, speak, then stop. The take opens in the editor.

Your recording is stored as a WAV that is never modified afterwards. Every
change you make is stored as an edit list on top of it, so nothing is
destructive and everything is undoable.

## 3. Clean up the take

Work on a selection of the waveform, or on the whole take:

- **Trim** — remove everything outside the selection.
- **Fade** — smooth the start/end of the selection.
- **Normalize** — bring the level up to a consistent peak.
- **Delete** / **Silence** — cut a section out, or quieten it.
- **Cleanup** — open the Cleanup panel and stack passes for noise, hum and
  sibilance. Drag the divider to compare cleaned vs. original, and undo any
  pass you don’t like.

Importing instead of recording? Drag a WAV, FLAC or MP3 onto the window (or
press `Ctrl+O`). Aura converts it to a working copy in mono 48 kHz and keeps a
note of the original file — the original is never changed.

## 4. Export

Choose **Export**, pick WAV or FLAC, and Aura writes a flattened copy of your
take. Exports land in `Documents\Aura Recordings` unless you choose another
folder. Your project keeps autosaving as a `.aura` file next to the take.

## Where things are saved

| | Windows | Linux |
|---|---|---|
| Exports | `Documents\Aura Recordings` | `~/Documents/Aura Recordings` |
| Projects, imports, settings | `%APPDATA%\Aura` | `~/.local/share/Aura` |
| Program | `%LOCALAPPDATA%\Programs\Aura` | `~/.local` |

## Build from source

You need Rust (edition 2024 — check `rust-version` in the workspace
`Cargo.toml`) and, on Windows, the MSVC toolchain. The first build downloads
and compiles the full dependency stack (Rune, wgpu, …), so it can take a
while; later builds are incremental.

```bash
cargo build --workspace
cargo run -p aura-app
```

Checks before committing:

```bash
cargo fmt
cargo clippy --workspace -- -D warnings
cargo test --workspace
```

### Windows release build and installer

```powershell
pwsh -File packaging\build-windows.ps1
```

This builds the release app (icon and version info embedded, no console
window) and compiles `packaging\dist\Aura-<version>-setup.exe` with NSIS
(`scoop install nsis` if you don’t have it). Details:
[`packaging/README.md`](../packaging/README.md).

### Linux build

Build inside Linux (WSL Debian works), from the repo root:

```sh
packaging/linux/build-linux.sh
```

One-time system packages (Debian/Ubuntu, as root):

```sh
apt-get install -y build-essential pkg-config cmake git curl ca-certificates \
  libasound2-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libx11-xcb-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev \
  libxcb-xfixes0-dev libfontconfig1-dev libfreetype-dev libxcursor-dev \
  libxrandr-dev libxi-dev libegl1-mesa-dev libvulkan-dev mesa-vulkan-drivers
```

The script writes `packaging/dist/aura-<version>-linux-<arch>.tar.gz`.
Under WSL it builds into the Linux filesystem (`~/.cache/aura-target`) —
linking on the Windows drive is much slower.

## Troubleshooting

- **No recording level / no microphone.** Check your OS microphone privacy
  settings and that the right input device is selected. Inside WSL there is
  no sound card, so recording won’t work there — the editor still runs.
- **Cleanup model list.** The built-in noise model needs no setup. The
  optional DeepFilterNet backend downloads on demand from the Cleanup panel
  into the app’s `tools\` folder; nothing else is fetched, ever.
- **First build is slow.** Expected — the Rune/wgpu stack is large. Builds
  after the first are incremental.
- **Lost a take?** Projects autosave next to the take as `<take>.aura`;
  imports live in the imports folder in the table above.

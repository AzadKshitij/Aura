# Aura

<p align="center">
  <img src="packaging/icons/aura.png" alt="Aura icon" width="96">
</p>

<p align="center">
  <strong>A Windows-first desktop recorder and cleanup editor for voice.</strong><br>
  One take, one track, local AI, no cloud.
</p>

Aura records a single take, then cleans it up in place: trim, fade, normalize,
remove noise and hum. Your source recording is never rewritten — every change
is an entry in an undoable edit list, and Export flattens that list to a new
file. Everything runs on your machine; nothing is uploaded anywhere.

## Features

- **Record** one mono take at 48 kHz, with live levels and a waveform.
- **Edit** with trim, fade, normalize, delete and silence, all undoable
  (100-step undo history).
- **Cleanup** with stacked passes for noise, hum and sibilance. Noise removal
  runs locally (an embedded RNNoise-class model by default; DeepFilterNet is
  available as an optional download from the Cleanup panel).
- **Import** WAV, FLAC and MP3 files — by drag-and-drop, `Ctrl+O`, or the
  overflow menu. Each file is converted to a working copy beside a `.aura`
  project file; your original is never touched.
- **Export** the finished take to WAV or FLAC.
- **Projects** save as `.aura` files and autosave while you work, so a take is
  never lost.

## Download

Grab the latest build from [Releases](../../releases):

| Platform | File | Notes |
|---|---|---|
| Windows | `Aura-<version>-setup.exe` | Per-user installer, no admin prompt. Installs to `%LOCALAPPDATA%\Programs\Aura`. |
| Linux (x86_64) | `aura-<version>-linux-x86_64.tar.gz` | Extract, run `./install.sh`, then launch `aura`. |

Updating is easy: just run the newer setup over your existing install. It
upgrades in place and keeps your projects, settings, imports and any
downloaded cleanup models.

## Quick start

1. Install Aura (above) and launch it. It opens on the Record screen.
2. Press **Record**, speak, and stop. Your take opens in the editor.
3. Select audio and use **Trim**, **Fade**, **Normalize**, **Delete** or
   **Silence**. Everything can be undone.
4. Open **Cleanup** to stack noise/hum/sibilance passes and compare before
   and after.
5. **Export** to WAV or FLAC when it sounds right.

New to Aura, or building from source? See the
[Getting Started guide](docs/GETTING_STARTED.md).

## Where your files live

| What | Windows | Linux |
|---|---|---|
| Exports | `Documents\Aura Recordings` | `~/Documents/Aura Recordings` |
| Projects & imports | `%APPDATA%\Aura` | `~/.local/share/Aura` |
| Installed app | `%LOCALAPPDATA%\Programs\Aura` | `~/.local` (via `install.sh`) |

Uninstalling removes the program only — your recordings, projects and imports
stay where they are.

## Build from source

Needs Rust (edition 2024; see `rust-version` in `Cargo.toml`) and, on Windows,
the MSVC toolchain.

```bash
cargo build --workspace
cargo run -p aura-app
```

For release builds, the Windows installer and the Linux tarball, see
[`packaging/README.md`](packaging/README.md).

## Project layout

| Crate | Responsibility |
|---|---|
| `aura-app` | Process entry point and wiring |
| `aura-ui` | Rune views — Record, Edit, Cleanup, Export |
| `aura-doc` | Project file, edit list, undo history |
| `aura-audio` | Output and transport (playback) |
| `aura-record` | Microphone capture (WASAPI on Windows) |
| `aura-dsp` | Effects: hum, de-ess, loudness |
| `aura-ai` | Local noise-removal models |
| `aura-io` | WAV/FLAC/MP3 reading, WAV/FLAC export |
| `aura-wave` | Waveform peaks and geometry |

## Documentation

The behavioral contract for v1 lives in [`docs/aura/`](docs/aura/README.md).
Requirement IDs (`REC-07`, `EDT-26`, `CLN-09`) are stable and are cited in
commits, tests and reviews. If documents disagree, `docs/aura/05-decisions.md`
wins.

## License

MIT — see `license = "MIT"` in `Cargo.toml`.

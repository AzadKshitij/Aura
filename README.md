# Aura

Aura is a Windows-first desktop recorder and cleanup editor for voice. One take, one track, local AI, no cloud.

You record a single take, then clean it up in place: trim, fade, normalize, remove noise and hum. The source WAV is never rewritten; an ordered edit list produces the current audio, so every change is undoable. Export flattens that list to a new file.

Built in Rust 2024 on the MSVC toolchain, with Rune for the UI pinned to a dev revision.

## Docs

The behavioral contract for v1 lives in [`docs/aura/README.md`](docs/aura/README.md). Read only the document your task needs. Requirement IDs are stable; cite them in commits, tests and reviews. `docs/aura/05-decisions.md` wins over every other document.

## Build

```bash
cargo build --workspace
cargo run -p aura-app
```

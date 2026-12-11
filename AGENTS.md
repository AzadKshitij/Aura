# Aura — agent guide

Aura is a Windows-first desktop recorder and cleanup editor for voice. One take, one track, local AI, no cloud. Rust 2024, MSVC toolchain, Rune UI pinned to a dev revision.

## Docs

Start at `docs/aura/README.md`. Read only the document your task needs, not all six. Requirement IDs (`REC-07`, `EDT-26`, `CLN-09`) are stable and must be cited in commits, tests and reviews. `docs/aura/05-decisions.md` wins over every other document.

## Layout

- `aura-app` — process, wiring.
- `aura-ui` — Rune views only.
- `aura-doc` — project, edit list, undo.
- `aura-audio` — output, transport.
- `aura-record` — WASAPI capture.
- `aura-dsp` — effects.
- `aura-ai` — local models.
- `aura-io` — file formats, export.
- `aura-wave` — peaks, geometry.
- `aura-bench` — measures the performance budgets of `docs/aura/04-engineering.md`: `cargo run --release -p aura-bench -- --check`.

## Rules

- Rune types stay inside `aura-ui`.
- No `unsafe`.
- Edition 2024.
- Run `cargo fmt` and `cargo clippy --workspace -- -D warnings` before finishing.
- Use the grep/read/glob tools rather than shell commands to search files.
- No cloud or network dependencies at runtime.
- After every two landed slices, launch the app (`cargo run -p aura-app`) and confirm it still opens before starting the next slice.
- If a model or provider hits a usage limit or is unavailable, switch to the next best available model and continue; never stall the work waiting on one model.
- Subagents run on OpenCode Go models only: `opencode-go/deepseek-v4.1-flash` for implementation, `opencode-go/glm-5.3` for review (never 5.4). A trivial review may use `opencode-go/hy4-flash`. `opencode-go/glm-5.3-flash` is the cheap GLM when 5.3's price matters. Do not dispatch to third-party providers.
- Rune's `--script` / `--window-script` physical key events do not reach `AppSpec::on_key` in this app (taps by element key work). Verify keyboard shortcuts with real OS input: `WScript.Shell` `AppActivate` + `SendKeys`, and check the result visually or by its effect on disk.
- To stop a subagent there is no cancel: a follow-up message starts a new run on that session, so every "stop" message revives it. Revert its files, do not message it again, and let its current turn finish; confirm `session.status` is `idle` before assuming it stopped.

## Build

```bash
cargo build --workspace
cargo run -p aura-app
```

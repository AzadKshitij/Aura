---
title: Aura v1 — documentation set
status: draft, ready for implementation planning
updated: 2026-12-06
---

# Aura v1

Aura is a Windows-first desktop recorder and cleanup editor for voice. One take, one track, local AI, no cloud.

This folder is the behavioral contract for v1. The Stitch export in `C:\Projects\Aura\aura` is the visual reference; these documents decide what every control does.

## Read by task

| Task | Read first | Then |
|---|---|---|
| Understand the product | `01-product.md` | `03-interaction-spec.md` § Model |
| Build or change a screen | `02-design-contract.md` | `03` for that screen |
| Implement the audio engine | `04-engineering.md` | `03` § Model, § Edit |
| Write tests | `03` § Acceptance | `05-decisions.md` |
| Change a behavior | `05-decisions.md` | `03`, then `02` if visual |
| Generate new visuals | `01-product.md` | `02-design-contract.md` |

## Source of truth

1. `05-decisions.md` wins over everything.
2. `03-interaction-spec.md` wins over the visuals.
3. `02-design-contract.md` wins over individual screens.
4. The Stitch HTML is reference for layout and style, not behavior.

If two documents disagree, stop and add a decision to `05` before coding.

## Status

- Visuals: four screens exported (Record, Edit, Clean, Export). The component sticker sheets referenced by the design system were not exported.
- Behavior: specified in `03` with stable IDs.
- Code: working record → edit → clean → export path on Windows. `aura-record` captures the mic, `aura-doc` holds the edit list and 100-state undo, `aura-wave` builds peaks, `aura-dsp` does hum/de-ess/loudness, `aura-ai` runs an embedded RNNoise-class noise model behind a backend registry as the default and fallback (D-16, D-19), with an optional external DeepFilterNet CLI backend selected in the Cleanup model list and an explicit model downloader with progress and Cancel (D-20), `aura-io` reads WAV/FLAC/MP3 and streams and exports WAV/FLAC, `aura-audio` plays through cpal, and `aura-ui` draws Record, Edit, Cleanup and Export. Long renders run on workers (D-18). Edits autosave to `<take>.aura`; a launch with no arguments starts on Record and does not reopen the last project (D-26).
- Cleanup redesign (Slices 11–16, `08-cleanup-redesign-plan.md`): Cleanup is a non-modal dock under the timeline (D-28) with a live audition loop that follows the draft (D-29), a three-way monitor (Original, Cleaned, Removed) with Peek, a Strength macro, a local deterministic Auto-detect scan with Found chips, Start from and timeline pins (D-30), and a fluid dock that scales with the window (D-31 tiers for pins only, sizing by D-32); requirements are CLN-13..CLN-24 in `03`. Known gaps are named in `08` § 10.1.
- Import: specified in `03` § Import and D-27. Aura opens WAV, FLAC, MP3 and `.aura` projects by drop, `Ctrl+O` or the Record overflow, converting each audio file to a mono 48 kHz working WAV in `%APPDATA%\Aura\imports` beside its `.aura`, with the original path kept as `origin` and 2 h / 4 GiB caps.
- Kept out of the first-run flow by decision: model setup stays dropped (D-17; the model is embedded). Extra model files are optional and only fetched when the user presses download (D-20).

## Location

This set lives at `docs/aura/` in this repository. It is the behavioral contract for v1; the project's `AGENTS.md` points here.

## How agents should use this

- Read this file and the one document your task needs. Do not read all six by default.
- Requirement IDs (`REC-05`, `EDT-13`) are stable. Cite them in commits, tests and reviews.
- Do not invent behavior. If a case is not covered, add an open question to `05`.
- When a decision changes, update `05` first, then the affected requirement.
- Keep the visual deltas in `02` in sync with any new screen.

## Glossary

- **Take**: one continuous recording, stored as an immutable WAV.
- **Source**: the take's WAV. Never rewritten.
- **Edit list**: ordered operations applied to the source to produce the current audio.
- **Operation**: one entry in the edit list (trim, fade, cleanup, …).
- **Selection**: a time range. Independent of the playhead.
- **Playhead**: the current time position.
- **Sheet**: a transient panel over the canvas (Cleanup, Export).
- **Cleanup pass**: one adjustable group of passes (noise, hum, sibilance). Passes stack in list order.
- **Export**: flattening the edit list to a new file.
- **Import**: the converted working copy of an opened audio file (mono, 48 kHz, 32-bit float) and its project in the imports folder, not the file the user handed over.
- **Origin**: the untouched original path an import came from; metadata only, never written.

## Files

- `01-product.md` — users, scope, non-goals, success criteria.
- `02-design-contract.md` — tokens, type, components, visual deltas.
- `03-interaction-spec.md` — every control, state, shortcut and acceptance scenario.
- `04-engineering.md` — crates, data model, pipelines, budgets, build order.
- `05-decisions.md` — decisions, open questions, change log.
- `06-feature-plan.md` — Slices 1–5 (input device, loudness, MP3, click-free cuts, silence and markers).
- `07-pro-ux-plan.md` — Slices 6–10 (navigation, loop and speed, clip-safe metering, voice cleanup presets, export delivery).
- `08-cleanup-redesign-plan.md` — Slices 11–16 (the Cleanup dock, live audition, Auto-detect) and its acceptance report.
- `09-memory-plan.md` — Slices 17–22 (memory for long takes: remove whole-take copies, then block-based render); D-37 accepted: Phase A (17A, 17, 17B, 18) first, Phase B decided after measuring.

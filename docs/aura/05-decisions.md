---
title: Aura — decisions and open questions
status: living document
---

# Decisions

A decision is added here before it changes a requirement. Status values: **accepted**, **proposed**, **required**, **rejected**.

- **D-01 · One take per window.** Accepted. Every recording is written to disk immediately; a new take never destroys the old one. Cost: no project browser in v1; `Recent` covers it.
- **D-02 · Immutable source plus edit list.** Accepted. The WAV is never rewritten; edits are ordered operations. Cost: every render path must understand the edit list.
- **D-03 · Autosave, no Save dialog.** Accepted. The project saves 1 s after a change. Cost: no explicit “save” moment; export is the only output.
- **D-04 · Esc stops recording, never discards.** Accepted. Discard is explicit and confirmed. Cost: one extra step to throw away a bad take.
- **D-05 · Cleanup is one adjustable operation.** Accepted for the spec. Reopening edits the same operation; it never stacks. Cost: users cannot apply two different noise profiles to different ranges in v1.
- **D-06 · Loudness is one value shared by Cleanup and Export.** Accepted for the spec. Changing either place updates the other and turns the cleanup pass on. Cost: the export sheet cannot override loudness independently.
- **D-07 · Delete ripples, Backspace silences.** Proposed. `Delete` removes time; `Backspace` keeps time. This is the Audacity pair and the safest default for voice. Needs confirmation.
- **D-08 · Track fader is clip gain; M is monitor mute.** Proposed. Gain is baked into playback and export; mute only affects monitoring. The alternative, a monitor-only fader, makes the slider lie about the export.
- **D-09 · Edit actions stay in the top toolbar.** Proposed. Trim, Fade and Normalize remain where Stitch drew them; the selection readout carries context. The alternative is a floating toolbar over the selection.
- **D-10 · Mono in v1.** Proposed. Microphone and system audio are downmixed to mono. Cost: stereo system audio loses width; it keeps the edit model and export simple.
- **D-11 · First-run model install.** Required. A single sheet installs the on-device models; no account and no network afterward. `Later` disables the AI row and marks the chip amber.
- **D-12 · Visual deltas are part of v1.** Proposed, needs a visual pass. Close control on Cleanup, Export entry point, remove ARMED/S, replace the debug divider card, move the cleanup primary action, dynamic export fields, ink primary labels.
- **D-13 · Error color.** Proposed. Add `error #B23A1E` and `error-tint #FFF3EF` for inline errors only. The design system has no error token; using the record signal for errors would confuse the two.
- **D-14 · Primary label is ink, not white.** Accepted from the design system (`on-signal #171614`, 5.8:1). The current export uses white on vermilion (about 3.3:1); correct it when implementing.
- **D-15 · Window placement is not persisted.** Accepted 2026-12-05. The window opens at 1280 × 900 (minimum 1024 × 640) and does not remember size or position between launches. This overrides the "remembers size and position" clause of GLB-05; the minimum size and the narrow-width layout rules still stand. Cost: the window reopens at its default each time.
- **D-16 · Noise removal is an embedded RNNoise-class model.** Accepted 2026-12-05. The Cleanup noise row runs a recurrent on-device model in `aura-ai` (`nnnoiseless` 0.5.2, BSD-3-Clause, Xiph RNNoise weights embedded in the binary, about 85 KB), pure Rust, with no runtime network, no first-run download and no tract/ort. The **amount −6…−30 dB** maps monotonically to model strength as a wet/dry mix: `-6 dB` mixes a small amount of the model output, `-30 dB` uses it fully, so a larger number is never less reduction. A take that is not 48 kHz is resampled to 48 kHz for the model and restored to its own rate afterwards, deterministically. This replaces the STFT magnitude gate as the app's noise path; `aura-dsp::noise_removal` stays as the DSP-only fallback for environments without `aura-ai`. Cost: the model is fixed at build time and cannot be retrained per user.
- **D-17 · First-run model install is dropped.** Accepted 2026-12-05. Because the weights are compiled into the binary, there is nothing to install and nothing to download: **D-11, FR-01, FR-02, the `Learn noise` action of CLN-04 and the `Install model` / `Models missing` states of CLN-12 are superseded.** The `On device` chip (CLN-02) instead shows the model name, version and size. CLN-12 still covers a processing failure with `Try again`. Cost: shipping a new model means shipping a new build.
- **D-18 · Long renders run on workers.** Accepted 2026-12-05. Opening a take, re-rendering after any edit (trim, fade, normalize, delete, silence, clip gain, undo, redo), Cleanup Apply and the Cleanup preview all run off the UI thread. The UI thread only polls a shared job and keeps painting; it shows `Applying…` (CLN-10) or a processing line while work is pending, with `Cancel` where nothing has been committed. Cost: the drawn waveform can be one render behind a committed edit for its duration, and Export waits for a pending render before it starts.

- **D-19 · Model backends are pluggable behind a registry.** Accepted 2026-12-05. `aura-ai` exposes a `DenoiseBackend` trait (name, version, size, sample-rate handling, mono f32 denoise) and a `ModelRegistry` that lists the available models and picks the default. The embedded RNNoise-class backend is the only implementation in v1. The Cleanup noise row renders through the registry and the `On device` chip reads its metadata from the same registry, so a second backend can be added without touching `aura-ui`. Cost: one trait-object indirection per denoise call; the registry is a compile-time list, not a plugin loader.

- **D-22 · Cleanup gets its own toolbar button; export is always the primary.** Accepted 2026-12-06. The Edit toolbar keeps `Clean up audio` as a secondary button on the right, beside `Export audio →` as the primary; both are 32 pt tall like the bar's other buttons. This supersedes design-contract delta 5 (cleanup leaves the top toolbar) and the conditional primary of EXP-01. Reason: once cleanup was applied the old swap removed the only visible way back into the Cleanup sheet, and a 40 pt primary broke the bar's rhythm. Cost: one more button in the bar; at 1024 pt the selection readout truncates earlier, and the primary no longer advertises cleanup before the first apply.

- **D-23 · Primary buttons use white labels.** Accepted 2026-12-06 (product owner). `on-signal` becomes white in both themes for every signal-filled button. This supersedes D-14 and design-contract delta 7. Reason: the owner prefers white on the vermilion buttons; it matches the record glyph that was already white. Cost: light-theme contrast drops from 5.8:1 to about 3.3:1.

## Open questions

1. **Ripple versus silence.** Is `Delete` ripple and `Backspace` silence the right pair? (D-07)
2. **Fader semantics.** Clip gain or monitor volume? (D-08)
3. **Toolbar placement.** Top bar as drawn, or floating near the selection? (D-09)
4. **System audio channels.** Mono downmix or stereo? (D-10)
5. **Dark theme.** Not designed. Is it v1.1 or never?
6. ~~**Model runtime.**~~ Answered by D-16: embedded RNNoise-class model in `aura-ai`.
7. **Artboard height.** The export is 1440 × 1024; the design system says 900. Confirm the canonical frame.
8. ~~**First-run visual.**~~ Dropped by D-17: there is no install step.
9. **Future model backend.** Add an ONNX Runtime or OpenVINO backend for a DeepFilterNet-class model later, selected through the D-19 registry. Not in v1: no new dependency, no download path. Recommended default: keep the trait seam and decide after a benchmark.

## Change log

- **2026-12-05** — Initial document set created from the interaction draft. Four screens exported; behavior specified; no code.
- **2026-12-05** — D-15 added: window placement is not persisted; GLB-05's memory clause is dropped, its minimum size and narrow-width rules stay.
- **2026-12-05** — D-16..D-18 added: embedded model denoiser replaces the gate; first-run install and `Learn noise` superseded; long renders move to workers with a processing state. CLN-02/04/10/12, FR-01/02, `04`, README status updated.
- **2026-12-05** — D-19 added: model backends sit behind a trait and a registry so a later ONNX/OpenVINO model needs no UI change; open question 9 records that future backend.
- **2026-12-06** — D-22 added: cleanup keeps a toolbar button and export is always the primary, both 32 pt; delta 5 and EXP-01's conditional primary are superseded.
- **2026-12-06** — D-23 added: primary button labels are white in both themes; D-14 and delta 7 are superseded.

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

## Open questions

1. **Ripple versus silence.** Is `Delete` ripple and `Backspace` silence the right pair? (D-07)
2. **Fader semantics.** Clip gain or monitor volume? (D-08)
3. **Toolbar placement.** Top bar as drawn, or floating near the selection? (D-09)
4. **System audio channels.** Mono downmix or stereo? (D-10)
5. **Dark theme.** Not designed. Is it v1.1 or never?
6. **Model runtime.** Which on-device model and runtime, at what size and license?
7. **Artboard height.** The export is 1440 × 1024; the design system says 900. Confirm the canonical frame.
8. **First-run visual.** The model setup sheet has no Stitch screen yet.

## Change log

- **2026-12-05** — Initial document set created from the interaction draft. Four screens exported; behavior specified; no code.
- **2026-12-05** — D-15 added: window placement is not persisted; GLB-05's memory clause is dropped, its minimum size and narrow-width rules stay.

    ---
title: Aura — next-wave feature plan (Slices 1–5)
status: accepted plan
related: 01-product.md, 03-interaction-spec.md, 04-engineering.md, 05-decisions.md
---

# Feature Plan

This plan covers five high-impact slices for Aura while keeping its core identity: one take, one track, mono (D-10), local-only, `#![forbid(unsafe_code)]`, and no DAW bloat.

## Explicit non-goals

- **No 3 s count-in toggle.**
- **No stereo preservation mode for now** (everything stays mono per D-10).

## Visual mockups

Interactive HTML mockups using the exact Quiet Instrument design tokens (`crates/aura-ui/src/theme.rs`, D-23) live in `aura/mockups/`:

1. `aura/mockups/01-input-device-and-resampling.html`
2. `aura/mockups/02-loudness-and-leveler.html`
3. `aura/mockups/03-export-mp3-and-import.html`
4. `aura/mockups/04-live-waveform-pause-cuts.html`
5. `aura/mockups/05-truncate-silence-and-markers.html`
6. `aura/mockups/06-final-combined-ui.html` (final combined UI)

Later waves: mockups 07–12 are listed in `07-pro-ux-plan.md` § 2. Mockups 13–16 (`13-cleanup-live-dock`, `14-cleanup-tabs-sheet`, `15-cleanup-model-compare`, `16-cleanup-auto-detect`) are explorations superseded by `17-cleanup-dock-plus-autodetect` and `18-cleanup-responsive-tiers`, the references for `08-cleanup-redesign-plan.md` (Slices 11–16, landed 2026-12-08).

---

## Slice 1 — Input Device Switcher + Playback Resampling

**Goal:** Fix hardware compatibility for everyone (USB mics, audio interfaces, 44.1 kHz Bluetooth headsets, 96 kHz DACs).

- **UI changes (`aura-ui/src/record.rs`):**
  - Make `input_pill` an interactive button with `Glyph::ChevronDown` opening an anchored device popover (`REC-01`) showing a checkmark on the active device, sample rate, and a `Refresh devices` row.
  - Disable the pill while recording with tooltip `"Stop to change input"`.
  - Persist selected device ID in `settings_dir()` (beside `denoise-backend.txt`), falling back cleanly to the default input if disconnected.
- **Reuse existing code:**
  - UI: `components::popover`, `components::menu_row`, `Glyph::ChevronDown`, `Glyph::Check`, `Glyph::Retry`, `aura_ai::config::settings_dir`.
  - Capture: `negotiate`, `select_config`, `build_stream` in `crates/aura-record/src/lib.rs`.
  - Resampling: `aura_dsp::resample::{resample_to, scaled_len}` (backed by `rubato`).
- **Net-new additions:**
  - `aura-record`: `InputDeviceInfo`, `list_input_devices()`, `Recorder::open_device(device_id: Option<&str>)`, `Recorder::device_id()`.
  - `aura-audio`: depend on `aura-dsp`; relax `select_config` to fall back to the closest supported device sample rate when the exact take rate is unavailable; resample playback audio to the negotiated device rate on `Output::new`, `sync`, and `adopt`, while mapping `position_frames` / `seek_frames` / `set_stop_at` cleanly between take frames and device frames.

---

## Slice 2 — Loudness (`-14 / -16 / -23 LUFS`) + True-Peak Limiter + Voice Leveler

**Goal:** Make voice takes sound publish-ready with one toggle (`CLN-07`, `EDT-14`, `EXP-05`, D-06).

- **UI changes (`aura-ui/src/edit.rs`):**
  - Add **Voice leveler** row (toggle + `Amount` slider 0–100%, default 40%) and **Loudness** row (toggle + `-14 / -16 / -23 LUFS` segmented control, `-1.0 dBTP` ceiling, live sample measurement) to `cleanup_sheet`.
  - Mirror Loudness (`Off / -14 / -16 / -23`) in Export (`EXP-05`, D-06).
  - Add integrated loudness readout in Edit toolbar/title bar.
- **Reuse existing code:**
  - `cleanup_row`, `slider`, `segmented`, `CleanupDraft`, `cleanup_wav`, 7 s worker preview, `sanitize_sample`, `sanitize_amount`, `apply_cleanup`.
- **Net-new additions:**
  - Dependency: `ebur128 = "0.1"` in `crates/aura-dsp/Cargo.toml`.
  - `aura-dsp`: `leveler.rs` (`LevelerSettings`, `voice_leveler`), `loudness.rs` (`LoudnessTarget`, `LoudnessMeasurement`, `measure_loudness`, `normalize_loudness` with lookahead true-peak limiter at `-1.0 dBTP`).
  - `aura-doc`: optional `#[serde(default)]` fields on `CleanupRecord` (keeps `FORMAT_VERSION = 1`).

---

## Slice 3 — MP3 Export + M4A / OGG / Opus Import

**Goal:** Support the formats real users drag in from phones/Discord and export for podcasts/web (`EXP-04`, `EXP-07`, `EXP-12`).

- **UI changes (`aura-ui/src/edit.rs`, `app.rs`, `library.rs`):**
  - Enable `MP3` in `export_form` (128 / 192 / 256 / 320 kbps + 44.1 / 48 kHz); add 24-bit + sample rate options for WAV and sample rate for FLAC.
  - Add live estimated file size (`EXP-07`) and inline `"Replace existing file?"` confirmation (`EXP-12`).
  - Expand file picker and drop accept list to `wav, flac, mp3, m4a, mp4, ogg, opus, aura`.
- **Reuse existing code:**
  - `decode_with_symphonia`, `probe_with_symphonia`, `read_audio_limited`, `import_audio_limited`, `export`, `PartialFile`, `aura_dsp::resample_to`, `hound` 24-bit support.
- **Net-new additions:**
  - Upgrade `symphonia` to `0.6.1` (`isomp4`, `aac`, `ogg`, `vorbis`) + `symphonia-opus`.
  - Add MP3 encoder (`rusty_mp3` pure-Rust Apache-2.0 or `mp3lame-encoder` LGPL-3.0).
  - `WavFormat::Pcm24`, `ExportFormat::Mp3 { bitrate_kbps }`, `write_mp3_file`, `estimate_export_bytes`.

---

## Slice 4 — Click-Free Cuts + Live Recording Waveform + Pause/Resume

**Goal:** Make recording and cutting feel like a polished pro instrument (`REC-06`, `EDT-03`).

- **UI changes (`aura-ui/src/record.rs`, `edit.rs`):**
  - Live scrolling vermilion waveform canvas on Record with ruler ticks and head pinned at 70%.
  - Pause/Resume (`P`) button beside the 72 px Stop square (`Space`/`Esc` still stop and open Edit).
  - Brief `⌭` zero-crossing snap indicator on Edit selection release.
- **Reuse existing code:**
  - `BASE_BUCKET_FRAMES`, `PeakLevel`, `waveform_shape`, `Recorder::poll`, `WavWriter::write`, `Edit::Delete`, `trim_edits`.
- **Net-new additions:**
  - `aura-wave`: `LivePeaks` incremental bucket accumulator, `snap_zero_crossing(samples, frame, max_radius)`.
  - `aura-doc`: 5 ms equal-power `crossfade_splice` inside `Edit::Delete`.
  - `aura-ui/src/record.rs`: `Status::Paused`, `Take::live_peaks`, `Take::written_frames`, `toggle_pause()`.

---

## Slice 5 — Truncate Silence + Markers

**Goal:** Fast dead-air removal and instant jump-to-retake/chapter workflow.

- **UI changes (`aura-ui/src/edit.rs`, `record.rs`, `icons.rs`):**
  - Turn `Silence` toolbar button into a 2-action popover (`Silence selection` + `Truncate silence…` with threshold, min pause, keep duration sliders, live count/time-saved readout, dashed preview bands).
  - `⚑ Marker` button (`B`) on Record & Edit, `[` / `]` jump buttons in transport bar, ruler pins with click-to-rename/delete.
- **Reuse existing code:**
  - `Project::push_group(&[Edit])` (1-step Undo + Slice 4 crossfades), `popover`, `slider`, `toast_action`, `Timeline::time_to_x`, `Project::save` / `load`.
- **Net-new additions:**
  - `aura-dsp`: `silence.rs` (`SilenceSettings`, `find_removable_silences`).
  - `aura-doc`: `Marker { frame, label }` on `Project` with `#[serde(default)]` serialization and ripple-delete remapping.
  - `aura-ui/src/icons.rs`: `Glyph::Marker`.

---

## Verification cadence

- Keep `#![forbid(unsafe_code)]` across all crates and Rune types inside `aura-ui`.
- After each slice: `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- After every two landed slices: launch `cargo run -p aura-app` and confirm the window opens cleanly (`AGENTS.md`).

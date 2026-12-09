---
title: Aura — Cleanup Redesign Plan (Slices 11–16)
status: landed (Slices 11–16, 2026-12-08); decisions D-28..D-31 are recorded in 05-decisions.md and CLN-13..CLN-24 in 03-interaction-spec.md. Named gaps are listed in section 10.1.
related: 03-interaction-spec.md (CLN-01..CLN-24, GLB-05, GLB-07), 05-decisions.md, 07-pro-ux-plan.md
mockups: aura/mockups/17-cleanup-dock-plus-autodetect.html, aura/mockups/18-cleanup-responsive-tiers.html (the reference); 13-cleanup-live-dock, 14-cleanup-tabs-sheet, 15-cleanup-model-compare and 16-cleanup-auto-detect are explorations superseded by 17 and 18
---

# Cleanup Redesign — Live Dock + Auto-detect (Slices 11–16)

This is the execution plan for the "A + D" cleanup redesign: a **non-modal Live Dock** whose audio follows every change, plus a local **Auto-detect scan** that proposes the settings. It is written in the same style as `07-pro-ux-plan.md`: exact files, reuse tables, signatures, named tests, and exit criteria per slice. Section 2 defines what "success" means in numbers. Section 4 is the small-screen contract. Nothing here is built yet.

`05-decisions.md` wins over this document. Where this plan changes a decision or a requirement, the change is listed in section 3 and must be recorded in `05` in the slice that lands it, not afterwards.

---

## 0. Why — what is wrong today

Measured from the code, not guessed:

| Friction | Cause in code | Effect |
| :--- | :--- | :--- |
| Hearing a change needs a button press | `CleanupAudition::play(side)` plays one half and stops; a changed `CleanupPreviewKey` drops the audition, so every edit ends playback | After each slider move the user presses Preview again |
| A change waits for the previous render | `spawn_cleanup_preview` runs the whole chain (high-pass → noise → hum → de-ess → tone → leveler → loudness) on every key change; only one `render_job` at a time; 0.15 s debounce | Tone, de-ess and loudness tweaks pay for the denoiser every time |
| Superseded renders are not abandoned | `RenderShared.cancel` is checked only before the job starts | A fast drag queues stale work |
| Everything is behind a modal | CLN-01: 360 px sheet, scrim, focus trap | The timeline cannot be scrubbed or zoomed while tuning |
| The user must know what is wrong | Rows start from presets, not from the take | Novices guess; experts still open four rows |
| Whole-take context is lost | CLN-09/D-25: lane shows only the 7 s sample | The user cannot see where the problem is in the take |

Baseline click count to hear a cleaned result today: open Cleanup (1), pick a preset or toggle a row (2), press Preview (3), choose Cleaned or let it play (4). After each further edit: Preview again. Slice 16 records the measured baseline before anything is changed (step 11.0).

---

## 1. Workspace rules (unchanged from 07 §0, restated where this plan leans on them)

1. No `unsafe`; every crate keeps `#![forbid(unsafe_code)]`.
2. Rune types stay inside `crates/aura-ui`. New pure logic goes in `aura-dsp`, `aura-doc`, `aura-audio`, which must not import Rune.
3. Edition 2024; collapse nested `if let` into let-chains (clippy `collapsible_if` is an error).
4. No runtime network. The scan is local, deterministic DSP. No new model, no new crate.
5. Mono audio (D-10).
6. **No `.aura` schema change in any slice.** The dock, the scan result, Strength and the monitor are session state. Apply still appends the existing `Edit::Cleanup` (D-24), so one pass is still one undo step.
7. Design tokens only; no hex in `aura-ui`. Typographic minus (`−`) in every UI string.
8. After every slice: `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
9. After every second landed slice (after 12, after 14, after 16): launch `cargo run -p aura-app` and confirm it opens (AGENTS.md).
10. Cite requirement IDs in commits and tests. New IDs are defined in section 3.
11. Subagents: implementation on `opencode-go/deepseek-v4.1-flash`, review on `opencode-go/glm-5.3` (AGENTS.md). Hand each subagent one slice and this document, not the whole plan.
12. Keyboard is verified with real OS input (`WScript.Shell` `AppActivate` + `SendKeys`), because Rune `--script` key events do not reach `AppSpec::on_key`. Element-key taps may use `--script`.

---

## 2. Success criteria (the definition of done for the whole redesign)

The redesign is a success only if **every** row below passes on the reference machine and is recorded in the Slice 16 report. "Reference machine" = the development laptop; record its CPU in the report. All timings use the embedded RNNoise backend on a 7 s mono 48 kHz sample unless a row says otherwise.

### 2.1 Speed of feedback

| ID | Criterion | Pass threshold | How measured |
| :--- | :--- | :--- | :--- |
| S1 | Edit-to-audio latency for a **non-denoise** change (tone, de-ess, leveler, loudness, hum amount) while the loop plays | p50 ≤ 150 ms, p95 ≤ 300 ms | `CleanupLatencyProbe` (Slice 11): time from `set_draft` to the new buffer's first audible callback, 200 changes |
| S2 | Edit-to-audio latency for a **denoise** change (Strength, noise amount) | p95 ≤ 300 ms (GLB-07) | same probe |
| S3 | Edit-to-audio latency with the **external** DeepFilter backend | Old audio keeps playing without a gap; a `Rendering…` pill shows; new audio swaps in when ready. No pass/fail time | Manual + `swap_keeps_old_audio_until_ready` test |
| S4 | Slider drag | Never more than one render running and one queued; the newest value always wins; after release the final audio is the final value within S1/S2 | `drag_coalesces_to_latest` test |
| S5 | Side switch (Original ↔ Cleaned ↔ Removed) | Click-to-sound ≤ 30 ms; position inside the sample is preserved; no gap | `side_switch_is_gapless` test + stopwatch capture |
| S6 | Opening Cleanup on a typical take | Dock is on screen ≤ 100 ms; scan result ≤ 1.0 s after open; cleaned loop audible ≤ 1.2 s after open | Probe timestamps |
| S7 | Hot-swap click | The largest sample-to-sample step across a swap is ≤ 1.5× the largest step in the 100 ms before it | `swap_crossfade_has_no_click` test |

### 2.2 Fewer inputs

| ID | Criterion | Pass threshold |
| :--- | :--- | :--- |
| C1 | Open Cleanup → hear the suggested cleaned result | ≤ 1 input (button or `C`); audio starts by itself after the scan (Q1, decided: autoplay) |
| C2 | Open Cleanup → apply the suggestion | ≤ 2 inputs (`C`, `↵`), against 4+ today |
| C3 | Hear the effect of any single change | 0 extra inputs (loop is live); today 1 per change |
| C4 | Compare Original and Cleaned | 1 input (`1`/`2`, or one `\` press); today 2 |
| C5 | Hear what was removed | 1 input (`3`) |
| C6 | Scrub or zoom the take while Cleanup is open | Possible (dock is non-modal); today impossible |

### 2.3 Detection quality (Slice 14)

| ID | Criterion | Pass threshold |
| :--- | :--- | :--- |
| D1 | Synthetic fixture corpus (clean, hiss at 3 levels, 50 Hz hum, 60 Hz hum, rumble, sibilant, quiet, loud, hiss+hum+rumble combined) | 100% correct on/off decision per finding, severity within one step |
| D2 | A clean fixture | `Findings::is_clean()` is true and the dock says `Nothing to fix`; no pass is proposed |
| D3 | Scan cost, any take length | ≤ 1.0 s on the reference machine; analyses at most 12 five-second slices plus the first 2 s |
| D4 | Determinism | Same take → identical `Findings` and identical suggested `CleanupSettings`, bit for bit |
| D5 | Honesty | The dock says how much was scanned (`Scanned 12 spots · 1 min`) and that Apply processes the whole take |

### 2.4 Audio correctness

| ID | Criterion | Pass threshold |
| :--- | :--- | :--- |
| A1 | Live audition equals Apply | The Cleaned half equals `aura_doc::cleanup_wav(sample, settings)` sample for sample (same function) |
| A2 | Removed monitor | For a subtractive-only draft, `original − removed` equals `cleaned` within 1e-5 per sample |
| A3 | Stage cache is transparent | Cached render equals uncached render exactly, over 100 random settings changes |
| A4 | Strength anchor | Strength 60% equals the Podcast preset exactly |
| A5 | Apply is unchanged | One Apply appends one `Edit::Cleanup`; one Undo removes it (D-24); existing `.aura` files still load |

### 2.5 Small screens (detail in section 4)

| ID | Criterion | Pass threshold |
| :--- | :--- | :--- |
| R1 | Every size in the section 4 matrix | No clipped text, no overlapping controls, no horizontal scroll, `Fix all` and `Close` always visible |
| R2 | Minimum window 1024 × 640 | Lane ≥ 220 px tall and ≥ 600 px wide with the dock open; Fine-tune reachable |
| R3 | Lane height with the Fine-tune drawer open | ≥ 140 px at every size where the drawer is allowed |
| R4 | Width/height breakpoints | Switch exactly at `width > 1180` and `height ≥ 800`, from one pure function, covered by a table test |
| R5 | Resize while open | No state loss (draft, side, position, open drawer); layout settles within 250 ms |
| R6 | Windows display scaling 100/125/150% at 1920 × 1080 | Usable at all three; 150% is the 1280 × 720 logical size and uses the compact tier |

### 2.6 Regressions that must not happen

- Export, Apply, undo/redo and autosave behave exactly as before.
- All CLN-03..CLN-07 controls remain reachable (Fine-tune), with the same ranges.
- Cold start is not slower (launch check) and idle CPU with the dock closed is unchanged.
- `cargo test --workspace` is green and the existing cleanup tests pass unmodified, except where section 3 explicitly supersedes them.

---

## 3. Decisions and requirement changes (proposed)

### 3.1 Proposed decisions — to be added to `05-decisions.md`

- **D-28 · The Cleanup UI is a non-modal dock, not a modal sheet.** Supersedes CLN-01 (360 px sheet, scrim, focus trap) for cleanup only. The timeline stays interactive; `Esc` closes the dock and reverts the draft; `↵` applies. Cost: the transport and timeline share keys with the dock, so shortcuts need the conflict audit in Slice 12.
- **D-29 · Audition is a live loop that follows the draft.** Supersedes the manual Preview button in CLN-08. The loop keeps playing on a settings change: the new audio crossfades in over 8 ms at the playhead (a restart would click), and it keeps its position on a side switch. Old audio keeps playing until the new buffer is ready. The loop starts by itself when the scan finishes (owner decision, 2026-12-08); `Space` stops it.
- **D-30 · Auto-detect is a local, deterministic analysis, not a model.** No network, no ML, bounded cost (D3), reproducible (D4). The scan only proposes; the user can always override in Fine-tune.
- **D-31 · Cleanup layout follows a two-axis tier contract** (section 4). Amends GLB-05's width rule; it does not change the 1024 × 640 minimum.

### 3.2 Requirement IDs to add to `03-interaction-spec.md`

| ID | Requirement | Slice |
| :--- | :--- | :--- |
| CLN-13 | Live audition: the loop follows the draft; new audio crossfades in at the playhead; gapless side switch; old audio plays until the new is ready | 11 |
| CLN-14 | Strength: one macro; 60% equals the Podcast preset; drives noise, de-hum amount, de-ess and leveler amounts only | 12 |
| CLN-15 | Monitor: Original / Cleaned / Removed; `1` `2` `3` | 11, 13 |
| CLN-16 | Peek: `\` flips to Original and back | 13 |
| CLN-17 | Scan: local, bounded, deterministic; says what it scanned | 14 |
| CLN-18 | Start from: Suggested (when a scan exists), the voice presets, and Nothing | 14 |
| CLN-19 | Found list: findings with severity; each finding toggles its pass | 14 |
| CLN-20 | Dock tiers: wide/narrow × tall/short; compact strip at short height | 12 |
| CLN-21 | Fine-tune: drawer at wide+tall, docked 360 px sheet otherwise; all CLN-03..07 controls | 12 |
| CLN-22 | Pins and issue band: where the worst spots are; a pin moves the 7 s sample there | 15 |
| CLN-23 | Keyboard: `C` open, `Space` play/pause, `1/2/3`, `\`, `↵` apply, `Esc` close | 12, 13 |
| CLN-24 | Performance: S1–S7 of section 2.1 | 11, 16 |

### 3.3 Existing requirements this plan supersedes or changes

- CLN-01 → D-28 (modal → non-modal). Header, `On device` chip and `X` stay.
- CLN-08 manual Preview → D-29 (live loop). The 7 s window stays 7 s (`CLEANUP_SAMPLE_SECS`).
- CLN-09 sample-only lane → the lane shows the **whole take**; the 7 s sample is a labelled region with the Original/Cleaned overlay clipped to it. Reason: the overlay can only be truthful for the part that was rendered, and the user needs to see where in the take it sits. Mockups 13–16 still draw a whole-take overlay and are **not** the reference; 17 and 18 are.
- GLB-05 width rule: today "under 1200 px the edit actions collapse"; the code threshold is `COMPACT_READOUT_AT = 1_180` (`edit.rs:5557`). This plan uses the code value, `width > 1180` = wide, and the spec text should be corrected to 1180. The "under 900 px a sheet goes full width" clause is unreachable at the 1024 minimum and is left alone.

---

## 4. The small-screen contract (applies to Slices 12, 14, 15)

### 4.1 Why short heights are the main case, not the edge case

Windows scaling turns a 1920 × 1080 laptop at 150% into a 1280 × 720 logical screen, and a 1366 × 768 panel leaves under 700 px for the window. Both are `short`. **The compact tier is what most laptop users will see**, so it is designed first and the full-height dock is the enhancement.

### 4.2 One pure function decides the layout

```rust
// crates/aura-ui/src/cleanup_dock.rs  (new; no Rune types in the function)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockTier {
    pub wide: bool,   // window width  > 1180  (matches COMPACT_READOUT_AT)
    pub tall: bool,   // window height >= 800
}
impl DockTier {
    pub fn from_window(width: f32, height: f32) -> Self;
    /// Full dock (264/396 px) only when tall; otherwise the 152 px strip.
    pub fn compact_dock(self, fine_tune_open: bool) -> bool;     // !tall || (fine_tune_open && !full)
    /// Fine-tune opens as a drawer only at wide+tall.
    pub fn fine_tune_is_drawer(self) -> bool;                    // wide && tall
}
```

The width comes from `cx.window_size()`. The boundary values are constants, not literals in the view code. A table test covers 1023, 1024, 1180, 1181, 1280 across heights 639, 640, 799, 800, 900.

### 4.3 Tier table

| Tier | Window (examples) | Dock | Found list | Start from | Fine-tune | Timeline pins |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Wide + tall** (full) | 1280 × 900, 1440 × 900 | 264 px, 396 px when Fine-tune is open | Rows with severity bars | Chip row | **Drawer**, pushes the dock to 396 px | Pins with labels |
| **Wide + short** | 1280 × 720, 1366 × 700 | **152 px compact strip** | Single chip row | Chip row | Docked 360 px sheet | Pins as dots with a tooltip |
| **Narrow + tall** | 1024 × 900 | 264 px | Rows, no severity bars | **Menu** | Docked 360 px sheet | Pins with labels |
| **Narrow + short** (minimum) | 1024 × 640 | **152 px compact strip** | Single chip row, no per-chip delta | **Menu** | Docked 360 px sheet | Dots |

The compact strip holds, in one 152 px band: the monitor segmented control, Strength, the chip row, `Fix all` and `Close`. `Fix all` and `Close` never move between tiers, so muscle memory carries across.

### 4.4 Geometry budget at the minimum window (1024 × 640)

- Body height after title, toolbar and transport is about 468 px. The compact strip takes 152 px, leaving a lane of about 226 px. Floor: **lane ≥ 220 px**.
- With the Fine-tune sheet open at this size the dock stays compact, the sheet takes 360 px of width, and the lane keeps 1024 − 360 = 664 px of width. Floor: **lane ≥ 600 px wide**.
- The drawer exists only at wide+tall, where a lane of ≥ 140 px remains with it open (the 800 px threshold is derived from this: at 800 px the measured lane is 142 px).

### 4.5 Rules every control must follow

1. No control is ever clipped or scrolls horizontally. If it does not fit, it drops to the next lower tier's form (severity bars → none → chips; chips → menu).
2. Minimum hit target 32 px tall in every tier. Chips may be 28 px wide-short only if padded to 32 px hit height.
3. Text never wraps inside a chip or button; labels shorten (`Start from` → icon + menu, `Fine-tune` → `Tune`) before they wrap.
4. Keyboard focus order is the same in every tier. Tab order: monitor → Strength → Start from → Found → Fine-tune → Fix all → Close.
5. Resize while open keeps all state (R5). Layout is recomputed from `DockTier` every frame; no layout state is cached.
6. Reduced motion (GLB-06): the drawer and dock change tier with opacity only, 0 ms.
7. The dock never covers the transport. Play/pause and the time readout stay on screen in every tier.

---

## 5. Slice 11 — Live audition engine

**Goal:** after any change the user hears the new result with no button press, in about 150–300 ms, without gaps or clicks.

**Requirements:** CLN-13, CLN-15 (Original/Cleaned part), CLN-24. **Decision:** D-29.

### 5.1 Existing code to reuse (do not rewrite)

| Need | Reuse | Where |
| :--- | :--- | :--- |
| Run the passes on a sample | `aura_doc::cleanup_wav(&Wav, CleanupSettings) -> Rendered` | `aura-doc/src/lib.rs:564` |
| Worker thread with panic catching and cancel flag | `spawn_worker`, `RenderShared` (`cancel`, `outcome`, `finished`) | `aura-ui/src/edit.rs:9478` |
| The sample window and slicing | `CLEANUP_SAMPLE_SECS`, `slice_wav`, `mono_samples`, `hum_probe` | `edit.rs:110`, `9427..9475` |
| Loudness readouts, peaks | `measure_loudness`, `Peaks::build` | as used in `spawn_cleanup_preview` |
| Loop and stop points | `Output::set_loop_range`, `seek_frames`, `set_stop_at` | `aura-audio/src/output.rs:1110..1132` |
| Swapping a playing buffer while keeping position, play state and loop | `Player::replace_playback(buf, position, playing, loop_range)` and the poll/generation pattern of `set_playback_rate` | `aura-audio/src/player.rs:157`, `output.rs:1145..1224` |
| Memo key | `CleanupPreviewKey` | `edit.rs:737` |

### 5.2 Step 11.0 — Measure the baseline (before changing anything)

Add the temporary `CleanupLatencyProbe` (a `#[cfg(test)]`-gated or example-only helper, not shipped) and record: settings change → preview ready → first audible callback, for 200 tone/de-ess/noise changes; plus the click count above. Write the numbers into the Slice 16 report as "before". Without a baseline, S1–S7 cannot be judged.

### 5.3 Step 11.1 — Stage cache in `aura-doc`

The expensive stage is the denoiser; the stages after it are cheap. Cache each stage's output keyed by the settings of that stage **and every stage before it**.

```rust
// crates/aura-doc/src/stages.rs  (new, re-exported from lib.rs)
pub struct StageCache { /* up to 7 entries: (prefix_key, Arc<Vec<f32>>) */ }

impl StageCache {
    pub fn new() -> Self;
    pub fn clear(&mut self);                         // on take change or backend change
}

pub struct StagedRender {
    pub cleaned: Wav,
    /// Output of the subtractive stages only (high-pass, noise, hum, de-ess); used by Removed.
    pub subtractive: Wav,
    pub failures: Vec<String>,
    pub recomputed_from: usize,                      // first stage that ran; for tests/metrics
}

pub fn cleanup_wav_staged(
    wav: &Wav,
    settings: CleanupSettings,
    cache: &mut StageCache,
    cancel: &AtomicBool,                             // checked between stages
) -> Result<StagedRender, Cancelled>;
```

Rules: the stage order is exactly `apply_cleanup`'s (high-pass, noise, hum, de-ess, tone, leveler, loudness). A stage reuses the cache only if its own settings and all earlier ones are bit-equal. The backend token (`aura_ai::selection().key()`) and `backend_ready` are part of the noise stage key. `cleanup_wav` keeps its signature and becomes a thin wrapper, so Apply and export are untouched and A1 holds by construction. `Cancelled` returns between stages, so the denoiser is never torn mid-run.

### 5.4 Step 11.2 — Audition buffer with a swap in `aura-audio`

```rust
// crates/aura-audio/src/output.rs
/// Replace the playing buffer with `buffer`, keeping the play state, the loop range and a
/// position given as an offset into the current segment. Crossfades over `crossfade_frames`.
pub fn swap_buffer(&self, buffer: Arc<Wav>, position: usize, loop_range: Option<(usize, usize)>, crossfade_frames: usize);
```

Rules: the audio callback stays allocation-free; the old `Arc<Wav>` is returned to the control thread through a retire queue instead of being dropped in the callback (check what `replace_playback` does today and follow it if it already does this). Crossfade is 8 ms linear, done in `Player::pull` from the old and new buffers. Add the audition buffer layout: segments `Original | Cleaned | Removed` back to back, each `half_frames` long, so a side switch is one `seek_frames` plus one `set_loop_range`, with no buffer change.

### 5.5 Step 11.3 — Live audition controller in `aura-ui`

Replace `CleanupAudition` with `LiveAudition` in `crates/aura-ui/src/cleanup_dock.rs` (new module; keep `edit.rs` from growing).

```rust
pub enum Monitor { Original, Cleaned, Removed }

pub struct LiveAudition {
    output: Output,
    segment_frames: usize,
    monitor: Monitor,
    playing: bool,
    generation: u64,           // bumped on every draft change; stale results are dropped
}
impl LiveAudition {
    pub fn set_monitor(&mut self, m: Monitor);                   // keeps in-segment position
    pub fn install(&mut self, buffer: Arc<Wav>, generation: u64);// crossfaded swap, ignores stale
    pub fn restart(&mut self);                                   // to the start of the segment
    pub fn toggle_play(&mut self);
}
```

Behaviour:
1. **Draft change** → bump `generation`, set the cancel flag of the running job, start (or queue, latest wins) a new job, `restart()` the loop. Old audio keeps playing until `install` for the newest generation arrives.
2. **Job result** → drop it if `generation` is stale, else `install` it (S3, S4).
3. **Side switch** keeps the position inside the sample and does not restart (S5).
4. **Take change or dock close** → stop the output, clear the `StageCache`.
5. The 0.15 s debounce becomes 60 ms. With the stage cache and cancellation it only absorbs key repeat.

### 5.6 Files

- `crates/aura-doc/src/stages.rs` (new), `lib.rs` (wrapper + re-export).
- `crates/aura-audio/src/output.rs`, `player.rs` (`swap_buffer`, crossfade).
- `crates/aura-ui/src/cleanup_dock.rs` (new: `Monitor`, `LiveAudition`, the job plumbing).
- `crates/aura-ui/src/edit.rs` — remove the manual Preview path; route the existing sheet to `LiveAudition` (the dock UI arrives in Slice 12; this slice keeps the current sheet so it can ship alone).

### 5.7 Required tests (Slice 11)

`aura-doc`: `staged_render_matches_cleanup_wav_exactly` (A1/A3, 100 random settings), `changing_tone_reuses_denoise_stage`, `changing_backend_invalidates_noise_stage`, `cancel_returns_between_stages`, `empty_settings_returns_input`.
`aura-audio`: `swap_keeps_position_play_state_and_loop`, `swap_crossfade_has_no_click` (S7), `swap_never_allocates_in_callback` (by construction + review), `side_switch_is_gapless` (S5).
`aura-ui`: `draft_change_restarts_loop_and_keeps_old_audio_until_ready` (S3), `drag_coalesces_to_latest` (S4), `stale_generation_result_is_dropped`, `take_change_stops_audition_and_clears_cache`, `monitor_switch_keeps_segment_position`.

### 5.8 Exit criteria

- A1, A3, A5, S1, S2, S4, S5, S7 pass; S3 passes manually with the DeepFilter backend if installed (record "not installed" otherwise).
- The Preview button no longer exists; the existing sheet still opens and applies.
- Before/after latency numbers are in the report.

---

## 6. Slice 12 — Dock shell, Strength, Fine-tune and the tier contract

**Goal:** replace the modal sheet with the non-modal dock and make it correct at every window size in section 4.

**Requirements:** CLN-14, CLN-20, CLN-21, CLN-23 (partly). **Decisions:** D-28, D-31. **Reference:** mockups 17 and 18.

### 6.1 Reuse

The row controls, ranges and labels for CLN-03..CLN-07 (noise, hum, de-ess, high-pass, tone, leveler, loudness) and the preset definitions move into Fine-tune **unchanged**; this slice re-parents them, it does not rewrite them. The `On device` chip, the model picker and its Download flow (CLN-02, CLN-12, D-20) move into the dock header. Apply and `Remove last cleanup` keep their code paths (CLN-11).

### 6.2 Strength

```rust
// aura-ui/src/cleanup_dock.rs
/// 0.0..=1.0. Piecewise-linear anchors per follower: 0 → minimum, 0.6 → Podcast preset, 1.0 → maximum.
pub fn settings_for_strength(strength: f32, base: &CleanupSettings) -> CleanupSettings;
pub fn strength_for_settings(settings: &CleanupSettings) -> Option<f32>;   // None when edited by hand
```

| Follower | 0% | 60% | 100% |
| :--- | :--- | :--- | :--- |
| Noise removal | −6 dB | Podcast default (−18 dB) | −30 dB |
| De-hum amount | 0 (off) | preset amount | 100 |
| De-ess amount | 0 (off) | preset (40) | 70 |
| Leveler amount | 0 (off) | preset amount | 100 |

Strength never touches high-pass, tone or loudness (taste and delivery, not repair). Editing a follower by hand in Fine-tune makes Strength show `Custom` and stops it driving that follower until moved again. The anchors come from `CleanupSettings` ranges in `aura-dsp` (CLN-04..CLN-06), not new literals.

### 6.3 Layout

- Module `cleanup_dock.rs` holds `DockTier` (section 4.2), the dock view, the Fine-tune view, and `dock_tier_tests`.
- Dock content, wide+tall: header (title, `On device` chip, Close) → monitor segmented control → Strength → (Start from, Found arrive in Slice 14; until then a plain preset menu) → Fine-tune toggle → `Fix all` (this label is `Apply` / `Add cleanup pass` when there is nothing to fix, matching CLN-11).
- Compact strip: one 152 px band as in section 4.3.
- Fine-tune: drawer at wide+tall (pushes the dock to 396 px); otherwise a docked 360 px sheet to the right of the lane. Never an overlay on the lane.
- Lane: whole take, the 7 s sample as a labelled region (`Sample M:SS.d – M:SS.d · 7.0 s`), Original ghost / Cleaned ink clipped to that region (CLN-09 as amended). The divider drag and double-click-to-50% from CLN-09 stay.
- Non-modal: no scrim, no focus trap. `Esc` order follows GLB-01: Fine-tune sheet/drawer, then the dock (reverting the draft).

### 6.4 Keyboard (conflict audit first)

Before binding `C`, `1`, `2`, `3`, `\`, list every existing `AppSpec::on_key` binding in `aura-ui/src/lib.rs` and `edit.rs` and confirm none collides; the speed and zoom keys from Slices 6–7 are the likely conflicts. Record the audit table in the PR. If a key collides, the dock binding applies only while the dock has focus and the existing one wins elsewhere. Text-field focus disables all of them (GLB-01).

### 6.5 Files

`aura-ui/src/cleanup_dock.rs` (dock view, tier, Strength), `aura-ui/src/edit.rs` (remove the modal sheet and scrim, mount the dock, route keys), `aura-ui/src/lib.rs` (pass window size into the edit view if it is not already available there).

### 6.6 Required tests (Slice 12)

`dock_tier_table` (R4, the grid in section 4.2), `strength_60_equals_podcast_preset` (A4), `strength_endpoints_match_ranges`, `hand_edit_makes_strength_custom`, `fine_tune_is_drawer_only_when_wide_and_tall`, `compact_dock_below_800_height`, `resize_keeps_draft_side_and_drawer` (R5), `esc_order_fine_tune_then_dock`, `apply_still_appends_one_pass` (A5), `dock_is_non_modal_timeline_still_scrubs` (C6), `reduced_motion_uses_opacity_only`.

### 6.7 Exit criteria

- R1–R6 pass at the full matrix in section 10 (screenshots stored with the report).
- C2 passes with presets standing in for the scan (`C`, `↵`).
- A4, A5, C6 pass. Launch check passes (second landed slice).

### 6.8 Status as landed

Shipped: the non-modal dock (two-row 152 pt strip), Strength (`apply_strength`, `strength_readout`: `Off` / `NN%` / `Custom`), the preset chip row (wide) and preset menu (not wide), the docked 360 pt Fine-tune sheet, the sample region and draggable divider on the lane, and the key set (`Esc` order preset menu → model menu → Fine-tune → dock, `↵` apply, `Space` listen, `1` / `2` monitor).

Deliberately not yet done, and why:

- **264 pt full dock and Fine-tune drawer.** Landed 2026-12-09 as a fluid dock (D-32): 152 pt at 640 to 264 pt at 800, Found rows, Strength column and Monitor card. The Fine-tune drawer was dropped on request; Fine-tune stays the docked 360 pt sheet.
- **Pins as dots / severity bars.** They belong to Slices 14 and 15.
- **Toolbar rests while the dock is up** (`inert`), and every key outside the dock set is swallowed, so no edit can change the take under a pending draft. The timeline (click-seek, drag-select) stays live (C6). This is stricter than D-28's wording and can be relaxed once draft invalidation on an edit is designed.
- **Reduced-motion test.** The dock has no motion of its own, so there is nothing to switch off yet.
- Strength sets de-hum and de-ess **on** only above 60%, so 60% is exactly the Podcast repair set (A4).

---

## 7. Slice 13 — Removed monitor and Peek

**Goal:** the user can hear exactly what was taken out and flip to the original instantly.

**Requirements:** CLN-15, CLN-16, CLN-23. 

### 7.1 Removed

`Removed = original − subtractive`, where `subtractive` is the `StagedRender::subtractive` output from Slice 11 (high-pass, noise, hum, de-ess only; tone, leveler and loudness are not subtractive and are excluded so Removed never contains "the volume change"). It is the third segment of the audition buffer, so it costs one more subtraction per render and nothing at playback.

Alignment must be exact. Add a test with a fixture that proves each subtractive stage is sample-aligned with its input; if the RNNoise or DeepFilter path introduces latency, compensate in `cleanup_wav_staged` before the subtraction rather than in the UI.

### 7.2 Peek

`\` toggles the monitor between Original and the previous side. Aura cannot yet prove Rune delivers key-release (a search of `edit.rs` finds only `key_repeat`), so the shipped behaviour is **tap to flip, tap to flip back** with a visible `Peeking at Original` pill. If Rune gains key-up, a hold variant can be added later without changing this behaviour. `Esc` also returns from Peek.

### 7.3 Tests

`removed_plus_cleaned_equals_original_for_subtractive_only_draft` (A2), `removed_excludes_tone_and_loudness`, `removed_is_silent_when_nothing_enabled`, `peek_flips_and_returns_to_previous_side`, `peek_pill_shown_while_peeking`, `esc_leaves_peek_before_closing_dock`.

### 7.4 Exit criteria

A2 passes, C4 and C5 pass, S5 still passes with three segments, peek verified with real `SendKeys`.

### 7.5 Status as landed

Shipped: the audition buffer is Original | Cleaned | Removed (`StagedRender::removed_wav`, one subtraction per render); a three-way monitor in the dock with keys `1` / `2` / `3`; `\` Peek (tap to flip to Original at the same place, tap again to return) with a `Peeking at Original` pill on the lane; `Esc` ends a Peek before it closes any menu, sheet or the dock; choosing a side by hand ends a Peek.

Proven by tests: `removed_plus_cleaned_equals_original_for_subtractive_only_draft` (A2, mono and stereo, in `aura-doc` and through the app's audition buffer), `removed_excludes_tone_and_loudness`, `removed_is_silent_when_nothing_enabled`, `each_subtractive_stage_is_sample_aligned_with_its_input` (a voiced burst's onset through high-pass, RNNoise, de-hum and de-ess is no later than the input's, so no latency compensation is needed), `peek_*`, `esc_leaves_peek_before_closing_dock`, and every side-to-side switch keeping its offset with three segments (S5).

Not yet done: peek verified with real `SendKeys` (C4/C5 by ear), and the Removed monitor on a real output device.

---

## 8. Slice 14 — Auto-detect scan, Found list and Start from

**Goal:** the dock opens already knowing what is wrong with this take and proposes the settings.

**Requirements:** CLN-17, CLN-18, CLN-19. **Decision:** D-30.

### 8.1 Reuse

`resolve_hum_target` (hum frequency), `measure_loudness` (take loudness), `aura_dsp` biquads and the noise-floor machinery already used by the leveler and silence detector (`find_removable_silences` computes frame levels; reuse its frame-RMS helper rather than writing another), the Slice 9 preset table.

### 8.2 Analysis in `aura-dsp`

```rust
// crates/aura-dsp/src/analyze.rs  (new)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Severity { None, Mild, Moderate, Strong }

pub struct Findings {
    pub hiss: Severity,                 // from the noise floor
    pub noise_floor_db: f32,            // 10th percentile of frame RMS
    pub hum: Option<HumFinding>,        // { hz: f32 (50|60), level_db: f32 }
    pub rumble: Severity,               // energy below 80 Hz relative to speech band
    pub sibilance: Severity,            // 4–9 kHz excess on voiced frames
    pub level_spread_db: f32,           // leveler need
    pub loudness_lufs: Option<f32>,
    pub scanned_secs: f32,              // honesty readout (D5)
    pub worst_spots: Vec<Spot>,         // for Slice 15 pins: (secs, kind, severity)
}
impl Findings { pub fn is_clean(&self) -> bool; }

pub fn analyze(samples: &[f32], sample_rate: u32) -> Findings;
pub fn suggest(findings: &Findings) -> CleanupSettings;
```

Cost bound (D3): analyse the first 2 s (hum, as `hum_probe` does) plus up to 12 five-second slices spread evenly over the take; never the whole take. Pure function, no randomness, no threads (D4). Initial severity thresholds, to be tuned against the corpus and then frozen in a test: hiss Mild above −60 dBFS noise floor, Moderate above −50, Strong above −42; rumble Mild when sub-80 Hz energy is within 12 dB of the speech band, Moderate 8 dB, Strong 4 dB; sibilance and level spread tuned the same way. These numbers are starting points, not facts; the fixtures decide.

`suggest` turns findings into a `CleanupSettings` (hiss → noise on at a Strength matching severity, hum → de-hum at the found frequency, rumble → high-pass 60/80/100 by severity, sibilance → de-ess, spread → leveler) and **never** enables tone, and enables loudness only if the take is outside −23..−14 LUFS.

### 8.3 UI

- Opening the dock starts the scan on a worker (cancel on close). While it runs the dock shows `Scanning on this device…`; the loop does not start yet.
- When it completes, the dock shows `Found N things` with one row per finding (severity bar at wide+tall, chip in compact), each with its pass toggle; and sets the draft to `suggest(...)`. The loop starts playing Cleaned by itself (Q1, decided).
- `Start from` menu: `Suggested` (first and default when a scan exists), the voice presets from Slice 9, `Nothing`. Chips in wide tiers, a menu at width ≤ 1180 (section 4.3).
- Clean take: `Nothing to fix` and the loop stays on Original; Tone and Loudness remain optional (Fine-tune).
- Scan off or failed: Start from falls back to presets; the dock says so and never blocks.
- Honest caption: `Scanned 12 spots · 1 min of 38 min`, and `Apply cleans the whole take`.

### 8.4 Fixture corpus (generated in tests, no binary assets)

Synthesised speech-like signal (shaped noise bursts) with known additions: clean; white/pink hiss at three SNRs; 50 Hz and 60 Hz hum with harmonics; 40 Hz rumble; sibilant boost; quiet (−40 dBFS peak); loud and clipped-adjacent; all of hiss+hum+rumble. Plus a manual check list of 5 real recordings (one clean, one hissy, one humming, one sibilant, one quiet) recorded in the report, since synthetic fixtures cannot prove real-world accuracy.

### 8.5 Tests

`aura-dsp`: `clean_fixture_has_no_findings` (D2), `hiss_severity_tracks_snr`, `hum_found_at_50_and_60` (D1), `rumble_found`, `sibilance_found`, `combined_fixture_finds_all_three`, `analyze_is_deterministic` (D4), `analyze_cost_is_bounded_for_long_take` (D3, 1 h synthetic), `suggest_never_enables_tone`, `suggest_enables_loudness_only_outside_range`, `suggest_is_empty_for_clean`.
`aura-ui`: `dock_runs_scan_on_open_and_cancels_on_close`, `suggested_draft_starts_cleaned_loop`, `clean_take_says_nothing_to_fix`, `start_from_falls_back_to_presets_when_scan_fails`, `scan_caption_states_coverage` (D5), `found_row_toggle_flips_its_pass`.

### 8.6 Exit criteria

D1–D5 pass, C1 passes, S6 passes, the five-recording manual check is recorded. Launch check passes (fourth landed slice).

### 8.7 Status as landed

Shipped: `aura_dsp::analyze` / `suggest` (bounded scan: whole take up to 60 s, otherwise up to twelve 5 s slices; hum probed on the first 2 s at 50 and 60 Hz) with the thresholds in `analyze.rs`; a scan worker that starts when the dock opens and is dropped when it closes (CLN-17). A finished scan sets the draft to the proposal and starts the Cleaned loop only while the draft is untouched and the take has no cleanup yet; a hand edit during the scan wins, and a clean take stays on Original. The proposal does not move Export's loudness target until the user applies it or picks `Suggested` from Start from (D-06). Found chips (one per finding, toggling its pass, CLN-19) sit in the dock's title row beside `Found N things` / `Scanning on this device…` / `Scan unavailable · pick a preset`. Start from (CLN-18) is a chip row above 1180 pt and a menu at or below it, `Suggested` first only when the scan has a proposal, then the four presets, then `Nothing`; the preset control left the Strength row. The status line reads `Scanned 12 spots · 1 min of 38 min` with the help `Apply cleans the whole take`.

Proven by tests: the fifteen `analyze` tests in `aura-dsp` (D1–D5 on synthetic fixtures), and in `aura-ui` `dock_runs_scan_on_open_and_cancels_on_close`, `suggested_draft_starts_cleaned_loop`, `clean_take_says_nothing_to_fix`, `start_from_falls_back_to_presets_when_scan_fails`, `a_hand_edit_during_the_scan_wins_over_the_proposal`, `found_row_toggle_flips_its_pass`; the caption wording is in `cleanup_dock::tests::scan_caption_states_coverage`. Snapshots checked at 1024×640 and 1440×900; launch check passed.

Not yet done: the five real-recording manual check (C1 on real audio), severity bars at wide and tall (chips only for now), and the sample band's own label on the lane. Pins on the timeline are Slice 15.

---

## 9. Slice 15 — Timeline pins and the issue band

**Goal:** show where in the take the problems are, and let one click audition the worst spot.

**Requirements:** CLN-22. Depends on Slice 14's `Findings::worst_spots`.

- Issue band: a thin strip under the ruler, up to 12 cells (one per scanned slice), tinted by the worst severity in that slice using `t.warning_tint` / `t.error_tint` and never a new colour.
- Pins: one per worst spot, at most 4, labelled (`Hiss`, `Sibilance`) when the lane is wide enough, dots with a tooltip otherwise (section 4.3). A pin moves the 7 s sample window there (the draft and monitor are kept; the loop restarts per D-29). Plosives get **no** pin (no fix exists for them; dropped from the mockup for that reason).
- Collision rule (the known gap in mockup 18): when the Fine-tune sheet is open or the lane is under 700 px wide, pins collapse to dots and pins within 24 px merge into one `+N` dot that opens a small list.
- The band and pins are display only and are hidden when the dock is closed.

Tests: `pins_limited_to_four`, `pin_click_moves_sample_window_and_restarts_loop`, `pins_collapse_to_dots_when_narrow`, `nearby_pins_merge`, `band_cells_use_theme_tints_only`, `no_plosive_pin`.

Exit criteria: R1 still passes with pins visible at every matrix size; C6 still passes; the sample region and the pins never overlap the ruler or the transport.

### 9.1 Status as landed

Shipped: `Findings::cells` (one `Cell` per scanned slice with its worst severity) beside `worst_spots`; the issue band along the top of the lane under the ruler (Mild and Moderate use `warning_tint`, Strong `error_tint`, each ruled underneath in the matching theme colour at 70%; clean slices draw nothing); up to four pins from `worst_spots`, each a dot with a 32 pt hit area, named when the dock is wide and tall, Fine-tune is closed, the lane is at least 700 pt wide and there are 84 pt to the next pin. Pins within 24 pt merge into a `+N` dot whose click opens a list of the merged spots. Clicking a pin or a list row moves the 7 s sample window to that spot (centred, held inside the take); the draft and monitor stay, the old render stops matching, and the loop restarts on the new render (D-29). `Esc` closes the `+N` list before the preset menu. Band and pins exist only while the dock is open and the scan is done. There is no plosive pin because no plosive spot exists.

Proven by tests: `aura-dsp` `cells_cover_each_slice_and_flag_the_noisy_one`, `degenerate_input_has_no_cells`; `cleanup_dock` `pins_limited_to_four`, `no_pin_without_a_fixing_pass`, `pins_collapse_to_dots_when_narrow`, `nearby_pins_merge`, `crowded_pins_lose_their_labels`, `pins_outside_the_view_are_dropped`, `band_cells_use_theme_tints_only`, `window_around_a_pin_is_centred_and_held_inside_the_take`; `aura-ui` `pin_click_moves_sample_window_and_restarts_loop`, `pin_list_is_the_innermost_layer_and_closes_with_the_dock`. Snapshots checked at 1440×900 (labelled) and 1024×640 (dots).

Not yet done: R1 and C6 across the whole size matrix (Slice 16), the `+N` list and a real mouse click checked by hand in the window, and pins at a zoomed-in view on a long take. The band sits on top of the lane's first 10 pt rather than as a separate strip, so the lane keeps its height.

---

## 10. Slice 16 — Acceptance, measurement and docs

No new features. This slice is the proof.

1. **Latency report.** Run the probe from step 11.0 on the final build; record before and after for S1, S2, S5, S6, S7.
2. **Size matrix.** Capture the dock at each size below with `--window-script`, at 100% scaling, and measure the lane with the script from mockup 18; attach the screenshots.

| Size | Tier | Required check |
| :--- | :--- | :--- |
| 1024 × 640 | narrow + short | lane ≥ 220 px tall, compact strip, Fine-tune as docked sheet, lane ≥ 600 px wide with it open |
| 1024 × 768 | narrow + short | same as above |
| 1024 × 900 | narrow + tall | 264 px dock, Start from as a menu, Fine-tune docked sheet |
| 1181 × 720 | wide + short | compact strip, chip rows |
| 1280 × 720 | wide + short (150% laptop) | compact strip; Fix all and Close visible |
| 1280 × 800 | wide + tall boundary | full dock, drawer, lane ≥ 140 px with the drawer open |
| 1440 × 900 | wide + tall | full dock, drawer |
| 1180 × 800 | narrow + tall boundary | menu for Start from, no drawer |

3. **Resize sweep.** Open the dock with a draft, a non-default monitor and Fine-tune open, then resize across every boundary in both directions; nothing resets (R5).
4. **Display scaling.** Repeat 1280 × 720 logical at 125% and 150% on a real display.
5. **Keyboard.** `SendKeys` pass over `C`, `Space`, `1`, `2`, `3`, `\`, `↵`, `Esc` including the focused-text-field case and the conflict audit result.
6. **Regression.** Full `cargo test --workspace`, Apply/undo/redo, an old `.aura` project, export of a cleaned take, idle CPU with the dock closed.
7. **Docs.** Record D-28..D-31 in `05-decisions.md`; add CLN-13..CLN-24 and the CLN-01/08/09 and GLB-05 amendments to `03-interaction-spec.md`; update `README.md` status and `06-feature-plan.md`; update the mockup index so 13–16 are marked "exploration, superseded by 17/18".
8. **Review.** One GLM-5.3 review pass over the whole diff against this document (AGENTS.md rule).

Exit criteria: every row in section 2 is checked off with evidence, or listed in the report as a named, accepted gap.

### 10.1 Slice 16 report

Reference machine: AMD Ryzen 7 PRO 8840U, 15 GB RAM, Windows 11. Timings are release builds of the test harness (`cargo test --release -p aura-ui -- preview_latency_probe scan_latency_probe --ignored --nocapture`); the two probes are `#[ignore]`d and live beside the tests in `edit.rs`.

**Latency (S1, S2, S6).** Worker path from a changed draft to the cached sample, a 7 s mono 48 kHz sample, 40 changes each, excluding the 30 ms debounce and the 16 ms poll:

| Change | p50 | p95 | With debounce and poll (p95) | Threshold |
| :--- | :--- | :--- | :--- | :--- |
| Tone, de-ess, leveler (S1) | 34 ms | 38 ms | about 85 ms | p50 ≤ 150, p95 ≤ 300 |
| Noise amount, denoise (S2) | 71 ms | 83 ms | about 130 ms | p95 ≤ 300 |

Scan (D3, S6): `analyze` on a 10 min take at 48 kHz took 80 ms (12 slices, 60 s read). Through the dock on a 2 min take, `open_cleanup` returned in under 1 ms, the scan result landed at 89 ms and the cleaned sample was ready at 138 ms (S6: scan ≤ 1.0 s, cleaned loop ≤ 1.2 s). The probe stops at the cached sample, so the last hop to the device callback (one output buffer plus the 8 ms crossfade) is not measured here.

**Size matrix (R1, R2).** `matrix.py` ran the app at each size in both the `cleanup` and `cleanup-fine` scenes and read the element tree (`--tree`). Every row: no control outside the window, no overlapping controls, no control under 32 pt tall, `Close` and Apply present.

| Size | Tier | Lane (w × h) | Lane with Fine-tune open (w) | Start from |
| :--- | :--- | :--- | :--- | :--- |
| 1024 × 640 | narrow + short | 976 × 246 | 616 | menu |
| 1024 × 768 | narrow + short | 976 × 374 | 616 | menu |
| 1024 × 900 | narrow + tall | 976 × 506 | 616 | menu |
| 1180 × 800 | narrow + tall | 1132 × 406 | 772 | menu |
| 1181 × 720 | wide + short | 1133 × 326 | 773 | chips |
| 1280 × 720 | wide + short | 1232 × 326 | 872 | chips |
| 1280 × 800 | wide + tall | 1232 × 406 | 872 | chips |
| 1440 × 900 | wide + tall | 1392 × 506 | 1032 | chips |

The lane is at least 220 pt tall and, with Fine-tune open at 1024, 616 pt wide (R2). The measurement found three controls under 32 pt (the dock's `Close` at 28, the Strength slider at 20 and the Start from chips at 30); the icon button in the dock is now 32 pt, the shared slider track 32 pt and the compact segmented segments 32 pt, and the matrix then ran clean. The lane figures include a 40 pt import banner that the test take shows ("Saved as take-N.wav…"); a normal take has more room. The 264 pt full dock and the drawer are deferred (`§ 6.8`), so wide and tall windows use the same 152 pt strip and R3 does not apply yet.

**Keyboard (real OS input).** `keys.ps1` started its own Aura process, checked before every key that the foreground window belonged to that process, sent real keys with `SendKeys` and captured the window each time. Verified: `C` opens the dock and the cleaned loop starts by itself (the button reads `Stop`); `2` and `3` pick Cleaned and Removed; `Space` stops the loop; `\` shows the `Peeking at Original` pill and a second `\` returns; `Esc` with a Peek active ends the Peek and leaves the dock open; `Enter` applies (the waveform and the −21.4 → −22.5 LUFS readout change, the dock reopens with `Applied` and `Add cleanup pass`); `Esc` then closes the dock. The pass found one defect: the Peek pill overlapped a pin at the top right of the lane, so it moved to the bottom right. Not covered: a focused text field (the dock has none), and the conflict audit beyond the keys the dock swallows.

**Evidence by row.**

| Row | Result | Evidence |
| :--- | :--- | :--- |
| S1, S2 | pass | probe above |
| S3 | gap | external DeepFilter backend not exercised; the old render keeps playing until `LiveAudition::install` swaps the new one in (code path), no timing required |
| S4 | pass | `a_settings_change_supersedes_the_running_preview_and_the_newest_wins` |
| S5 | partial | `side_switch_is_gapless_round_trip` proves the offset and the lack of a gap; click-to-sound ≤ 30 ms was not stopwatch-captured |
| S6 | pass | scan 89 ms, cleaned sample 138 ms; dock appears on the next frame by construction |
| S7 | pass | `swap_crossfade_has_no_click_on_the_first_pass` |
| C1, C2 | pass | real keys: `C` starts the loop, `C` then `Enter` applies |
| C3 | pass | the loop follows the draft (CLN-13) |
| C4, C5 | pass | real keys `1`, `2`, `3`, `\` |
| C6 | pass | real mouse: with the dock open and Fine-tune open, a click on the lane moved the playhead to 0:05.4 and the dock kept its state (`sweep.ps1`) |
| D1–D5 | pass on synthetic fixtures | 17 `analyze` tests; the five real recordings are not checked (gap) |
| A1 | pass | `the_live_preview_equals_a_plain_cleanup_after_a_late_stage_change` |
| A2 | pass | `removed_plus_cleaned_equals_original…` |
| A3 | partial | `identical_call_is_fully_cached`, `changing_backend_invalidates_the_cache`, `a_different_input_invalidates_the_cache` and the late-stage test above; no 100-change random run |
| A4 | pass | `strength_60_equals_the_podcast_preset` |
| A5 | pass | `applying_cleanup_is_one_undo_step_and_reopening_loads_it`; project-file tests |
| R1, R2 | pass | matrix above |
| R3 | not applicable | the drawer is deferred |
| R4 | pass | `dock_tier_table` |
| R5 | pass | live resize sweep on a real window with the dock open, Cleaned selected and Fine-tune open: 1200×780 → 1024×640 → 1500×900 → 1181×720 → 1180×800 → 1024×768 → 1200×780. Monitor, Fine-tune, Start from and the draft were unchanged at every step, and `Esc` then closed Fine-tune before the dock. (At the smallest sizes the OS window frame crops a few points from the capture; the layout itself is measured in the matrix.) |
| R6 | gap | display scaling at 125% and 150% needs a real display |
| Regressions | pass | `cargo test --workspace` green, fmt and clippy clean. Idle CPU of the debug build on the Edit screen is about 100% of one core with the dock closed (99.8–100%), with the dock open and the loop stopped (99.8%) and after closing it (99.4%); the build of the commit before Slice 11 measures the same (99.8–100%), so the redesign adds nothing. See the finding below. |

**Finding, not caused by this redesign:** `aura-app` keeps one core at about 100% while idle on the Edit screen, and the pre-redesign build does the same. Investigated afterwards (`Process.TotalProcessorTime` over 5 s windows, a suspended-thread stack sampler through `dbghelp`):

- It is **not Aura's or Rune's frame loop.** Exactly one thread burns the core. Its stack is `RtlUserThreadStart → BaseThreadInitThunk → AmdExtD3DCreateInterface+0x30ce → GetSettingsBlobsAll+… → RtlRunOnceExecuteOnce → RtlDelayExecution → NtWaitForSingleObject`: a worker thread started by the AMD user-mode graphics driver (Radeon Graphics, driver 32.0.22050.4002), sitting in a sleep loop. No Aura or Rune frame is on it. Rune's own idle warnings and stderr stay quiet.
- It is **release too**, not a debug artefact: the release build is 99.4–100% on the Edit screen. The Record screen idles at about 0–1% in both builds (an earlier note here said Record burned too; re-measured, it does not).
- It is **backend-independent** (`WGPU_BACKEND=dx12` and `=vulkan` both 99–100%) and **does not need frames**: a minimised window and a one-second take burn the same.
- It **goes away on the software adapter**: `WGPU_ADAPTER_NAME="Microsoft Basic Render" WGPU_BACKEND=dx12` idles at 0% with the Edit screen open and a take loaded (window alive, responding). So the trigger is something Edit asks of the GPU driver, and the spin is inside the driver.
- **Bisected to the Edit title bar, and to a threshold, not a widget.** With temporary env gates in `edit::view` (removed again), each of the waveform, playhead, ruler, toolbar, transport bar and the whole body could be taken out and the burn stayed at 99–100%. Taking out the whole title bar gave 0%. Inside it, the take title, format chip and "On device" chip each made no difference, and the fifth leading item, the autosave status row, decided it. But no single property of that row matters: the row with a dot and "Saving" burns, the same row without the dot is 0%, the same row without the dot but with "Saving…" burns again, and a plain text or a chip reading "Saving" is 0%. It flips on a size-like quantity (about one more dot or glyph), not on a role, label, colour or widget, and not on window size (1000×650 to 1500×900 all burn). That looks like a resource-size or batching boundary that Rune's draw data crosses and the AMD driver then answers with a spinning worker; it is not something one Aura widget does wrong.
- Not found: the exact quantity, and whether a newer or older Radeon driver, or another GPU, behaves the same. Both would need a second machine or a driver change; the next step there is to run the same build on a non-AMD GPU.

Aura cannot fix a driver thread, and removing the autosave row would only move the threshold. Treat it as a known issue on AMD Radeon Graphics 32.0.22050.4002 until it is reproduced on another GPU; if it does reproduce elsewhere, take it to Rune with this bisect. The software adapter (`WGPU_ADAPTER_NAME="Microsoft Basic Render"`) is a working override for anyone measuring idle CPU.

**Named gaps accepted for now:** the five-recording detection check (D1–D5 on real audio), S3 with the external backend, the S5 stopwatch, R6 on a real display, the idle-CPU finding above (an AMD driver thread; the Edit-screen trigger is still unfound), and the GLM-5.3 review pass of the whole diff (the AGENTS.md rule names OpenCode Go models, which this session cannot dispatch to; run it before release).

### 10.2 Fluid dock (2026-12-09, D-32)

The 264 pt dock the plan drew was built after the fact, as a fluid layout rather than named tiers, and checked against mockups 17 (1280 × 800) and 18 (1024 × 640). The size matrix (`--tree` over 12 sizes from 1024 × 640 to 1920 × 1080, each with and without the Fine-tune sheet) reports no control under 32 pt, no overlap, nothing clipped by the dock and no Rune warning; the lane is 246 pt at 1024 × 640 (152 pt dock), 294 pt at 1280 × 800 (264 pt) and 378 pt at 1440 × 900 (280 pt). The real-key pass (`C`, `2`, `Space`, `\`, `Esc`, `Enter`, reopen, `Esc`) passes on it. Light and dark were both rendered. Not done: the five-recording scan check, a stopwatch pass and R6, as before.

---

## 11. Execution order and dependencies

| Order | Slice | Depends on | Can ship alone? |
| :--- | :--- | :--- | :--- |
| 1 | 11 Live audition engine | — | Yes, behind the existing sheet |
| 2 | 12 Dock, Strength, Fine-tune, tiers | 11 | Yes; presets stand in for the scan |
| 3 | 13 Removed and Peek | 11, 12 | Yes |
| 4 | 14 Scan, Found, Start from | 12 | Yes; falls back to presets |
| 5 | 15 Pins and issue band | 14 | Yes |
| 6 | 16 Acceptance | all | — |

Slices 13 and 14 touch different files (13: staged subtraction and monitor; 14: `analyze.rs` and the Found UI) and could be done in parallel after Slice 12, but both edit `cleanup_dock.rs`, so run them one at a time unless each gets its own worktree.

---

## 12. Risks

| Risk | Likelihood | Mitigation |
| :--- | :--- | :--- |
| Hot-swap clicks or pops | Medium | 8 ms crossfade, S7 test, retire queue so the callback never frees memory |
| Denoiser latency makes Removed misaligned | Medium | Alignment test; compensate in `cleanup_wav_staged` |
| Stage cache serves stale audio after a backend download or take change | Medium | Backend token and `ready` in the noise key; `clear()` on take change; A3 test |
| Detection thresholds wrong on real voices | High | Synthetic corpus plus five-recording manual check; `Suggested` is a starting point and Fine-tune always overrides; thresholds frozen in tests once tuned |
| Autoplay on open surprises the user | Medium | Decided yes (Q1); the loop starts only after the user opened Cleanup, `Space` stops it, and the dock shows a clear `Playing cleaned` state. Revisit if testers report surprise |
| New keys collide with Slice 6–7 shortcuts | Medium | Conflict audit in Slice 12; dock-scoped bindings win only while the dock has focus |
| `edit.rs` (9,500+ lines) grows further | Certain without action | All new code in `cleanup_dock.rs`; `edit.rs` only mounts it |
| Compact strip too dense at 1024 × 640 | Medium | Section 4.5 rules; capture at the minimum size in every slice, not only in Slice 16 |
| Peek hold cannot be implemented (no key-up) | Known | Tap-to-flip shipped; hold is a later enhancement |

---

## 13. Out of scope

Stereo or per-channel cleanup (D-10), new DSP stages, a trained detection model, a whole-take (not 7 s) live overlay, saving Strength or the dock layout in `.aura`, per-range cleanup, plosive repair, cloud anything, a new theme. Mockups 13–16 are explorations and are not implemented.

---

## 14. Open questions (defaults apply unless the owner says otherwise)

- **Q1 — Autoplay. Decided: yes (product owner, 2026-12-08).** The cleaned loop starts by itself when the scan finishes, which is what makes C1 one input. `Space` stops it; it never starts before the user opened Cleanup. Record this in D-29 when that decision is added to `05`.
- **Q2 — Fix all vs Apply.** Default: one button, labelled `Fix all` when a suggestion is loaded and `Apply` / `Add cleanup pass` otherwise, same `↵` key and the same code path as today's Apply.
- **Q3 — Where the scan range comes from.** Default: spread over the whole take. If the user has a selection, should the scan use only the selection? Default: no; the sample window is separate from the selection.
- **Q4 — Shortcut `C`.** Default: `C` opens the dock when the transport has focus, subject to the conflict audit.

---

## 15. Final acceptance checklist

Status 2026-12-08, with evidence in section 10.1. `[x]` is done, `[~]` is done with a named gap.

- [~] Baseline numbers recorded before Slice 11 (step 11.0): no "before" figures were kept; the old path needed a `Preview` press per change.
- [~] S1–S7 pass with evidence (S3 and S5 have gaps).
- [x] C1–C6 pass.
- [~] D1–D5 pass on synthetic fixtures; the five-recording check is not done.
- [~] A1–A5 pass (A3 has no 100-change random run).
- [~] R1–R6 pass at every size in the matrix; screenshots are in the session scratchpad, not the repo (R3 not applicable, R6 gap).
- [x] Section 2.6 regressions: none; idle CPU is unchanged from before the redesign (but see the finding in 10.1).
- [x] D-28..D-31 recorded in `05`; CLN-13..24 and the amendments recorded in `03`; README and `06` updated.
- [x] `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` green; launch check passed after Slices 12, 14 and 16.
- [ ] GLM-5.3 review of the full diff done and its findings resolved.

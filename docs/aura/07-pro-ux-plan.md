---
title: Aura — Detailed Implementation Plan (Slices 6–10)
status: ready-to-implement blueprint
related: 01-product.md, 03-interaction-spec.md, 04-engineering.md, 05-decisions.md, 06-feature-plan.md
---

# Aura Pro & UX Polish — Detailed Implementation Plan (Slices 6–10)

This document is an **execution-ready engineering specification** for Slices 6–10. Every file path, existing function to reuse, exact struct/enum signature, DSP equation, UI element key, keyboard shortcut, persistence rule, and unit test is spelled out explicitly so any implementer (including small fast models) can implement one slice at a time without guesswork.

---

## 0. Non-Negotiable Workspace Rules

Every single edit across Slices 6–10 **must** obey all of these rules:

1. **Zero `unsafe`:** Every crate has `#![forbid(unsafe_code)]`. Never add `unsafe` or any dependency that requires `unsafe` in our workspace code.
2. **Rune boundary:** `rune::*` imports and UI types stay **strictly inside `crates/aura-ui`**. Never add `rune` to `aura-dsp`, `aura-doc`, `aura-audio`, `aura-record`, `aura-io`, or `aura-wave`.
3. **Rust Edition 2024 (`rust-version = "1.100"`):** Collapse nested `if let ... { if ... { } }` into let-chains (`if let ... && ...`) because `clippy::collapsible_if` is an error under `-D warnings`.
4. **No runtime network:** Zero network calls. Everything runs 100% locally.
5. **Mono audio (D-10):** Do not add stereo preservation; keep mono-first DSP (looping over channels if a multi-channel WAV is ever loaded, matching existing `aura-doc::apply`).
6. **Backward-compatible `.aura` schema (`FORMAT_VERSION = 1`):** Any new optional field in `crates/aura-doc/src/project_file.rs` **must** use `#[serde(default, skip_serializing_if = "Option::is_none")]` (or `Vec::is_empty`), so existing `.aura` files continue to load cleanly.
7. **Design tokens only:** In `aura-ui`, never hardcode hex colors; always use `Theme` fields (`t.canvas`, `t.surface`, `t.surface_subtle`, `t.text`, `t.text_muted`, `t.hairline`, `t.signal`, `t.on_signal`, `t.selection_tint`, `t.ready`, `t.ready_tint`, `t.warning`, `t.warning_tint`, `t.error`, `t.error_tint`, `t.waveform`).
8. **Typographic minus in UI strings:** Display negative dB/LUFS values with `\u{2212}` (`−16 LUFS`, `−12 dB`, `−1.0 s`), matching existing UI tests.
9. **Mandatory verification after every slice:**
   ```bash
   cargo fmt
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
   **Mandatory desktop launch check after every 2 landed slices (after Slice 7 and after Slice 9/10):**
   ```powershell
   cargo build -p aura-app
   powershell -NoProfile -Command '$p = Start-Process -FilePath "target\debug\aura-app.exe" -PassThru; Start-Sleep -Seconds 3; $p.Refresh(); Write-Output ("Alive=" + (-not $p.HasExited) + " Title=" + $p.MainWindowTitle + " Handle=" + ($p.MainWindowHandle -ne 0)); if (-not $p.HasExited) { $p.CloseMainWindow() | Out-Null; Start-Sleep -Milliseconds 600; if (-not $p.HasExited) { $p.Kill() } }'
   ```
   Confirm output prints `Alive=True Title=Aura Handle=True`.

---

## 1. Library & Dependency Audit (What to Install vs. What NOT to Install)

Before writing code, check what already exists in `Cargo.toml` and Rune so we never duplicate functionality or add heavy C/C++ bindings:

| Need | Library / Built-in Decision | Exact Reason |
| :--- | :--- | :--- |
| **Clipboard copy** (Slice 10 YouTube Chapters) | **DO NOT install `arboard` / `clipboard-win`** — reuse **`rune::Tx::copy(&mut self, text: impl Into<String>)`** | Rune already ships an async OS clipboard worker (`crates/rune/src/clipboard/tx.rs`) with headless memory-clipboard testing built in. |
| **Save `.txt` file dialog** (Slice 10 Chapters) | **DO NOT install `rfd`** — reuse **`rune::Tx::save_file(FileDialogOptions, callback)`** | Rune already has `native-file-dialog` enabled in workspace `Cargo.toml`. |
| **Wheel zoom & pan** (Slice 6) | **Reuse `rune::El::on_wheel` + `rune::WheelEvent`** | `WheelEvent` already exposes `e.dx`, `e.dy`, `e.x`, `e.y`, `e.mods.ctrl`, `e.mods.cmd`, `e.mods.shift`, `e.precise`. |
| **Output device listing & selection** (Slice 10) | **DO NOT add new audio crate** — reuse **`cpal = "0.18.2"`** already in `crates/aura-audio/Cargo.toml` | Exact same API already proven in `crates/aura-record/src/lib.rs` (`host.output_devices()`, `device.id()`, `device.description()`, `host.device_by_id(&parsed)`). |
| **Export sample-rate conversion** (Slice 10: 44.1 / 48 / 96 kHz) | **DO NOT add resampler** — reuse **`aura_dsp::resample::{resample_to, scaled_len}`** (backed by `rubato 5.1`) | Already deterministic, exact-length, and optimized at `opt-level = 3` in dev builds. |
| **High-pass & 3-band Voice Tone EQ** (Slice 9) | **DO NOT add `biquad` crate** — extend **`crates/aura-dsp/src/biquad.rs`** | `Biquad` already implements `f64` Direct Form II Transposed with `high_pass`, `low_pass`, `notch`, and `clamp_freq`. Adding RBJ `low_shelf`, `peaking_eq`, and `high_shelf` is ~45 lines of pure safe Rust with zero extra compile time. |
| **Natural-pitch playback speed 1×–2×** (Slice 7) | **Optional pure-Rust WSOLA in `crates/aura-dsp/src/timescale.rs`** (recommended — ~110 lines, zero deps, `#![forbid(unsafe_code)]`) | Popular C++ stretchers (`signalsmith-stretch`, `soundtouch`, `rubberband`) pull in C++ toolchains and `unsafe` FFI. A clean mono Hann-windowed WSOLA time-scaler in `aura-dsp` keeps zero FFI, works deterministically at 1.25×/1.5×/2× for speech, and runs off the audio callback when speed is changed (just like `resample_wav` in `aura-audio/src/output.rs`). |

**Summary:** **Zero new third-party crates are required** for Slices 6–10! Every piece builds cleanly on crates already compiled in the workspace (`rune`, `cpal`, `rubato`, `ebur128`, `realfft`, `serde`, `thiserror`).

---

## 2. Visual Mockups Reference

Open these interactive HTML mockups in any browser to inspect exact spacing, colors, labels, and layout before editing `aura-ui`:

1. **Slice 6:** `aura/mockups/07-waveform-navigation-and-handles.html`
2. **Slice 7:** `aura/mockups/08-loop-speed-and-preroll.html`
3. **Slice 8:** `aura/mockups/09-clipping-meter-and-retake.html`
4. **Slice 9:** `aura/mockups/10-voice-presets-tone-and-room-tone.html`
5. **Slice 10:** `aura/mockups/11-export-chapters-and-appearance.html`
6. **Combined v2:** `aura/mockups/12-final-combined-ui-v2.html`

---

## 3. Slice 6 — Waveform Navigation & Precision Selection

**Goal:** Let users drag selection in/out handles directly with ±5 ms zero-crossing snap, zoom around the mouse cursor with `Ctrl+Wheel`, pan horizontally with `Shift+Wheel` or horizontal trackpad scroll, and drag a zoomed overview minimap thumb when `zoom_percent > 100.0`.

**Files touched:** `crates/aura-ui/src/edit.rs` only.

### 3.1 Existing Functions to Reuse (DO NOT Rewrite)

| Symbol | Location in `crates/aura-ui/src/edit.rs` | Reuse for |
| :--- | :--- | :--- |
| `View { start_secs, end_secs }` | `pub struct View` | Coordinate math (`time_to_x`, `x_to_time`, `span`, `fraction`) |
| `zoom_view(duration, percent, anchor, fraction)` | helper near `zoom_to` | Computes clamped `[start_secs, end_secs]` keeping `anchor` at `fraction` of the viewport |
| `next_zoom_step` / `previous_zoom_step` | helper near `zoom_step` | Zoom ladder (`100..=800%`, `MIN_ZOOM`, `MAX_ZOOM`) |
| `frame_at_time(secs, sample_rate, total_frames)` | helper in `edit.rs` | Converts pointer time in seconds to clamped frame index |
| `Selection::new(a, b, total)` | `struct Selection` | Normalized `(start, end)` clamped to `total` |
| `snap_zero_crossing_interleaved(samples, channels, frame, radius)` | imported from `aura_wave` | ±5 ms (`ZERO_CROSSING_SNAP_MS`) zero-crossing edge snap |
| `waveform_shape_for_view(...)` | `pub(crate) fn waveform_shape_for_view` | Rendering the minimap's compact full-take waveform silhouette |
| `State::sync_gain_readout(&mut self)` | `impl State` | Re-syncing clip-gain slider after selection edges move |

### 3.2 Exact Data & Method Additions (`crates/aura-ui/src/edit.rs`)

1. **Add edge-drag state field to `State`:**
   ```rust
   /// Fixed opposite edge (in frames) while dragging a selection-in or selection-out handle.
   edge_drag_fixed: Option<usize>,
   ```
   Initialize `edge_drag_fixed: None` in `State::base(...)`.

2. **Extract reusable zero-crossing snap helper** from `State::finish_selection`:
   ```rust
   /// Snap `selection` edges to nearest zero-crossing within ±5 ms (`ZERO_CROSSING_SNAP_MS`).
   /// Returns `(snapped_selection, did_snap)`.
   fn snap_selection_edges(&self, selection: Selection) -> (Selection, bool)
   ```
   - Call `self.snap_selection_edges(selection)` inside `finish_selection` (removing duplicated code) AND inside `finish_edge_drag`.
   - Enforce minimum selection length `MIN_SELECTION_MS` (`min_frames`) before snapping.

3. **Add selection edge-handle drag methods on `State`:**
   ```rust
   fn begin_edge_drag(&mut self, drag_start_edge: bool) {
       let Some(sel) = self.selection else { return; };
       // If dragging the start handle, the fixed anchor is `sel.end`; if dragging end, `sel.start`.
       self.edge_drag_fixed = Some(if drag_start_edge { sel.end } else { sel.start });
   }

   fn update_edge_drag(&mut self, frame: usize) {
       let Some(fixed) = self.edge_drag_fixed else { return; };
       let total = self.take_frames();
       let sel = Selection::new(fixed, frame, total);
       if !sel.is_empty() {
           self.selection = Some(sel);
           self.sync_gain_readout();
       }
   }

   fn finish_edge_drag(&mut self, cancelled: bool, now: f64) -> bool {
       let Some(_fixed) = self.edge_drag_fixed.take() else { return false; };
       if cancelled {
           return false;
       }
       let Some(sel) = self.selection else { return false; };
       let (snapped_sel, snapped) = self.snap_selection_edges(sel);
       self.selection = (!snapped_sel.is_empty()).then_some(snapped_sel);
       self.snap_indicator_until = snapped.then_some(now + SNAP_INDICATOR_SECS);
       self.sync_gain_readout();
       snapped
   }
   ```

4. **Add cursor-centered wheel zoom & horizontal pan methods on `State`:**
   ```rust
   /// Zoom in (`zoom_in == true`) or out around `anchor_secs` keeping it at screen fraction `fraction` in `0.0..=1.0`.
   pub fn zoom_at_time(&mut self, zoom_in: bool, anchor_secs: f64, fraction: f64) {
       if !self.has_take() || self.duration_secs <= 0.0 {
           return;
       }
       let target = if zoom_in {
           next_zoom_step(self.zoom_percent)
       } else {
           previous_zoom_step(self.zoom_percent)
       };
       self.zoom_percent = target.clamp(MIN_ZOOM, MAX_ZOOM);
       self.view = zoom_view(
           self.duration_secs,
           self.zoom_percent,
           anchor_secs.clamp(0.0, self.duration_secs),
           fraction.clamp(0.0, 1.0),
       );
   }

   /// Shift the visible zoomed viewport horizontally by `delta_secs`, clamped to `0.0..=duration_secs`.
   pub fn pan_by_secs(&mut self, delta_secs: f64) {
       if self.zoom_percent <= MIN_ZOOM || self.duration_secs <= 0.0 || !delta_secs.is_finite() {
           return;
       }
       let span = self.view.span().min(self.duration_secs);
       let max_start = (self.duration_secs - span).max(0.0);
       let start = (self.view.start_secs + delta_secs).clamp(0.0, max_start);
       self.view = View {
           start_secs: start,
           end_secs: (start + span).min(self.duration_secs),
       };
   }

   /// Center the zoomed viewport on `center_secs` (used when clicking/dragging the minimap).
   pub fn pan_to_center_secs(&mut self, center_secs: f64) {
       if self.zoom_percent <= MIN_ZOOM || self.duration_secs <= 0.0 {
           return;
       }
       let span = self.view.span().min(self.duration_secs);
       let max_start = (self.duration_secs - span).max(0.0);
       let start = (center_secs - span * 0.5).clamp(0.0, max_start);
       self.view = View {
           start_secs: start,
           end_secs: (start + span).min(self.duration_secs),
       };
   }
   ```

### 3.3 UI Wiring in `ready_body` (`crates/aura-ui/src/edit.rs`)

1. **Interactive Selection Edge Handles:**
   Replace the static `selection-in` / `selection-out` 1 px overlays with interactive 12 pt-wide hit targets (`Cursor::ResizeEw`) centered on `x0` and `x1`, each containing:
   - The 1.5 px vertical `t.signal` line, AND
   - A centered 9 × 24 pt pill handle (`radius(3.0)`, `fill(t.signal)`, `border(1.5, t.surface)`) positioned at `y = (height - 24.0).max(0.0) * 0.5`.
   - Attach `.on_drag(...)`:
     - `Phase::Down`: `state.begin_edge_drag(is_start)`
     - `Phase::Move`: convert `(edge_x + d.dx)` via `view.x_to_time(..., width)` → `frame_at_time(...)` → `state.update_edge_drag(frame)`
     - `Phase::Up`: `if state.finish_edge_drag(d.cancelled(), tx.clock()) { tx.wake_after(Duration::from_secs_f64(SNAP_INDICATOR_SECS)); }`

2. **Wheel Zoom & Pan on `waveform-lane`:**
   Chain `.on_wheel(move |s: &mut S, e, _tx| { ... })` onto `lane`:
   - If `e.mods.ctrl || e.mods.cmd`:
     - If `e.dy != 0.0`: compute `frac = (e.x / width.max(1.0)).clamp(0.0, 1.0)` and `anchor = view.x_to_time(e.x, width)`, call `state.zoom_at_time(e.dy < 0.0, anchor, frac)`, return `true`.
   - Else if `state.zoom_percent > MIN_ZOOM`:
     - Compute horizontal scroll delta: `let px_delta = if e.dx.abs() > 0.01 { e.dx } else if e.mods.shift { e.dy } else { 0.0 };`
     - If `px_delta != 0.0`: convert pixels to seconds via `let delta_secs = (f64::from(px_delta) / f64::from(width.max(1.0))) * view.span() * 1.5;`, call `state.pan_by_secs(delta_secs)`, return `true`.
   - Return `false` otherwise.

3. **Zoomed Overview Minimap Strip (`minimap_strip`):**
   - Only render above `ruler_row` when `state.zoom_percent > MIN_ZOOM && state.duration_secs > 0.0`.
   - Height `24.0` pt, full width, `radius(radius::SM)`, `fill(t.surface)`, `border(1.0, t.hairline)`, `clip_rounded(radius::SM)`, key `"edit-minimap"`.
   - Inside it:
     - Memoized full-take waveform `canvas(waveform_shape_for_view(state.sample_rate, total_frames, View::full(state.duration_secs), minimap_w, 24.0, t.text_muted.alpha(0.55), t.clear(), |s, e, c| peaks.columns(s, e, c)))`.
     - Selection tint band (if `state.selection` is `Some`).
     - Draggable viewport thumb at `x = (view.start_secs / duration) * minimap_w`, `w = ((view.span() / duration) * minimap_w).max(16.0)` with `border(1.5, t.text)` and `fill(t.text.alpha(0.06))`.
     - `.on_drag(...)` on the minimap container: `Phase::Down | Phase::Move` converts `d.x / minimap_w * duration_secs` and calls `state.pan_to_center_secs(center)`.

### 3.4 Required Unit Tests (Slice 6)

In `crates/aura-ui/src/edit.rs` `mod tests`:
1. `edge_drag_resizes_selection_and_snaps_to_zero_crossing` — verify dragging `in` and `out` handles independently, crossing past the opposite edge normalizes cleanly, and release snaps to a zero-crossing within 5 ms.
2. `wheel_zoom_at_time_keeps_anchor_under_cursor_and_pan_clamps_bounds` — verify `zoom_at_time(true, anchor, 0.35)` keeps `view.fraction(anchor)` ≈ `0.35`, and `pan_by_secs(-999.0)` / `pan_by_secs(999.0)` clamp cleanly to `[0, duration]`.

---

## 4. Slice 7 — Loop Selection (`L`), Playback Speed (`1×–2×`) & Pre-Roll (`Shift+Space`)

**Goal:** Let users loop a selection with `L`, review long takes at `1× / 1.25× / 1.5× / 2×` without chipmunk pitch, and press `Shift+Space` to start 1.0 s before the playhead or selection start.

**Files touched:**
- `crates/aura-dsp/src/timescale.rs` (new) + `crates/aura-dsp/src/lib.rs`
- `crates/aura-audio/src/transport.rs`, `player.rs`, `output.rs`
- `crates/aura-ui/src/edit.rs`

### 4.1 Existing Functions to Reuse (DO NOT Rewrite)

| Symbol | Location | Reuse for |
| :--- | :--- | :--- |
| `Transport::set_stop_at`, `Transport::seek_frames`, `Transport::pull_from` | `crates/aura-audio/src/transport.rs` | Extending playback range & looping without duplicating frame-copy logic |
| `resample_wav`, `scale_frame` | `crates/aura-audio/src/output.rs` | Pattern for transforming cached playback `Arc<Wav>` when speed changes & mapping frame indices back to take frames |
| `State::stop_at_selection_end`, `State::toggle`, `State::seek_frames` | `crates/aura-ui/src/edit.rs` | Controlling playback, pre-roll start, and loop range sync |
| `transport_bar`, `SHORTCUT_GROUPS`, `segmented`, `button_toolbar` | `crates/aura-ui/src/edit.rs` | Rendering `↻ Loop` and `1× / 1.25× / 1.5× / 2×` controls |

### 4.2 Step 1 — Pure-Rust Speech Time-Scaler (`crates/aura-dsp/src/timescale.rs`)

Create `crates/aura-dsp/src/timescale.rs` and export `pub use timescale::{PLAYBACK_RATES, time_scale_speech};` from `crates/aura-dsp/src/lib.rs`:

- **Constants:**
  ```rust
  pub const PLAYBACK_RATES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];
  ```
- **Function signature:**
  ```rust
  /// Time-scale mono `samples` by `rate` (e.g. `1.25`, `1.5`, `2.0`) while preserving voice pitch
  /// using Hann-windowed WSOLA (Waveform Similarity Overlap-Add).
  ///
  /// - `rate <= 1.01` or non-finite returns `samples.to_vec()` unchanged.
  /// - `rate` is clamped to `1.0..=2.0`.
  /// - Empty or very short buffers (< 2 windows) fall back safely without panicking.
  /// - Output length is `(samples.len() as f64 / f64::from(rate)).round() as usize`.
  pub fn time_scale_speech(samples: &[f32], sample_rate: u32, rate: f32) -> Vec<f32>
  ```
- **Exact WSOLA algorithm (deterministic, `#![forbid(unsafe_code)]`):**
  1. Window size `win = ((sample_rate as usize) * 24 / 1000).clamp(64, 2048)` (24 ms, forced even: `win & !1`).
  2. Synthesis hop `hs = win / 2` (50% overlap, so overlapping Hann windows sum to `1.0` everywhere — zero amplitude ripple!).
  3. Search tolerance `delta = hs / 2`.
  4. Hann window `w[i] = 0.5 * (1.0 - (2.0 * PI * i as f64 / win as f64).cos()) as f32`.
  5. Preallocate `target_len = ((samples.len() as f64) / f64::from(rate)).round().max(1.0) as usize` and `out = vec![0.0_f32; target_len]`.
  6. Copy first frame weighted by rising half-Hann (or copy `[0..hs]` directly so start has no fade-in dip).
  7. Loop `out_pos = hs`, `in_natural = (out_pos as f64 * f64::from(rate)).round() as usize`:
     - Natural continuation reference `ref_start = prev_in_start + hs`.
     - Search `offset` in `-delta..=delta` (step 2 for speed) around `in_natural` maximizing normalized cross-correlation $\sum_{k=0}^{hs-1} x[\text{ref}+k] \cdot x[\text{cand}+k]$ (using `f64` accumulators, guarding zero-energy silence by picking `offset = 0`).
     - Overlap-add `samples[best + i] * w[i]` into `out[out_pos + i]` for `i in 0..win` (clamped to buffer bounds).
     - Set `prev_in_start = best`, advance `out_pos += hs`.
  8. Sanitize every output sample with `sanitize_sample` (`util.rs`) and clamp to `[-1.0, 1.0]` only if inputs were within `[-1.0, 1.0]` (never NaN/Inf).

### 4.3 Step 2 — Loop Range & Playback Rate in `aura-audio`

1. **`crates/aura-audio/src/transport.rs`:**
   - Add field `loop_range: Option<(usize, usize)>` to `Transport` (initialized `None`).
   - Add method:
     ```rust
     /// Loop playback continuously between `start..end` (clamped to `0..=frames`).
     /// Pass `None` or an empty range to disable looping.
     pub fn set_loop_range(&mut self, range: Option<(usize, usize)>) {
         self.loop_range = range.and_then(|(s, e)| {
             let s = s.min(self.frames);
             let e = e.min(self.frames);
             (e > s).then_some((s, e))
         });
     }

     pub fn loop_range(&self) -> Option<(usize, usize)> {
         self.loop_range
     }
     ```
   - Update `Transport::pull_from`:
     - Inside the copy loop, if `let Some((loop_start, loop_end)) = self.loop_range`:
       - When `self.position_frames >= loop_start && self.position_frames < loop_end`, copy up to `(loop_end - self.position_frames).min(remaining_out_frames)`.
       - If `self.position_frames == loop_end`, immediately wrap `self.position_frames = loop_start` and keep filling `out` without pausing! (This gives sample-accurate gapless looping right inside the audio callback.)

2. **`crates/aura-audio/src/output.rs`:**
   - Add `playback_rate: f32` (default `1.0`) and `source_wav: Arc<Wav>` (the un-stretched take at take rate) to `Output`.
   - Add helper `prepare_playback_wav(source: &Arc<Wav>, device_rate: u32, playback_rate: f32) -> Arc<Wav>`:
     - Step A: If `playback_rate > 1.01`, run `aura_dsp::time_scale_speech` per channel on `source`.
     - Step B: Pass the result into existing `resample_wav(..., device_rate)`.
   - Update `scale_frame` / frame-mapping helper on `Output`:
     - `take_to_device_frame(frame) = scale_frame((frame as f64 / playback_rate as f64).round() as usize, take_rate, device_rate)`
     - `device_to_take_frame(frame) = (scale_frame(frame, device_rate, take_rate) as f64 * playback_rate as f64).round() as usize`
   - Expose methods on `Output`:
     - `pub fn set_loop_range(&self, range: Option<(usize, usize)>)` (converts take frames → device frames and sends a `Command::SetLoopRange(Option<(usize, usize)>)`).
     - `pub fn set_playback_rate(&mut self, rate: f32)` (clamps to `1.0..=2.0`, rebuilds playback buffer with `prepare_playback_wav`, preserves current take-frame position & playing state, and re-applies loop range).

### 4.4 Step 3 — Edit UI Wiring (`crates/aura-ui/src/edit.rs`)

1. **Add fields to `State`:**
   ```rust
   /// Loop selection toggle (`L`, view state — never saved).
   loop_enabled: bool,
   /// Playback speed multiplier (`1.0`, `1.25`, `1.5`, `2.0`, view state — never saved).
   playback_rate: f32,
   ```
   Initialize `loop_enabled: false`, `playback_rate: 1.0` in `State::base(...)`.

2. **Add methods on `State`:**
   - `pub fn toggle_loop(&mut self)`: flips `self.loop_enabled` and calls `self.sync_loop_range()`.
   - `fn sync_loop_range(&mut self)`: computes `let range = if self.loop_enabled { self.selection.filter(|s| !s.is_empty()).map(|s| (s.start, s.end)) } else { None };` and forwards it to `Playback::Device(output)` or `Playback::Silent(player)`. Call `sync_loop_range()` whenever `selection` changes or a render is installed!
   - Update `stop_at_selection_end(&mut self)`: return `false` immediately when `self.loop_enabled` is `true` so `poll` does not pause at selection end while looping!
   - `pub fn set_playback_rate(&mut self, rate: f32)`: updates `self.playback_rate` and calls `output.set_playback_rate(rate)` (and for `Playback::Silent`, stores/applies the speed multiplier in `advance_silent_playback`).
   - `pub fn play_preroll(&mut self)`: computes anchor frame = `self.selection.filter(|s| !s.is_empty()).map_or_else(|| self.position_frames(), |s| s.start)`, subtracts `self.sample_rate as usize` (`saturating_sub`, i.e., 1.0 s), calls `self.seek_frames(start)`, and starts playback if paused.

3. **Keyboard shortcuts in `on_key`:**
   - `Key::Text(" ")` with `event.mods.shift && no_command` → `state.play_preroll()`.
   - `Key::Text(typed)` if `typed.eq_ignore_ascii_case("l") && bare` → `state.toggle_loop()`.
   - Add `("L", "Loop selection")` and `("Shift+Space", "Play with 1 s pre-roll")` to `SHORTCUT_GROUPS` under `"Transport"`.

4. **Transport Bar UI (`transport_bar`):**
   - Right after the mono timecode, add:
     - A hairline divider (`w(1.0).h(20.0).fill(t.hairline)`).
     - `↻ Loop` button (key `"transport-loop"`, tooltip `"Loop selection"`, help key `"L"`, tinted with `t.selection_tint` + `t.signal` text/border when `state.loop_enabled`).
     - Compact segmented speed control (`1×`, `1.25×`, `1.5×`, `2×`, key `"transport-speed"`) calling `state.set_playback_rate(...)`. At or below 1340 pt (D-33, D-36) `Loop` is a glyph and this control is a dropdown opening upward, with the same key.

### 4.5 Required Unit Tests (Slice 7)

1. `crates/aura-dsp/src/timescale.rs`:
   - `time_scale_1x_is_identity`
   - `time_scale_2x_halves_length_and_preserves_pitch_period` (feed a 220 Hz sine wave at 48 kHz; assert output length ≈ half, output finite, and zero-crossing frequency stays within ±5% of 220 Hz!)
   - `time_scale_silence_stays_silent`
2. `crates/aura-audio/src/transport.rs`:
   - `loop_range_wraps_seamlessly_across_pulls`
3. `crates/aura-ui/src/edit.rs`:
   - `l_toggles_loop_and_shift_space_starts_one_second_preroll`
   - `speed_selector_sets_playback_rate_without_editing_project`

---

## 5. Slice 8 — Clip-Safe Metering & Fast Retake

**Goal:** Show green / amber (`−12 dB`) / red (`−3 dB`) level zones with a decaying peak-hold tick and clickable `CLIP` latch on Record (plus compact output meter in Edit's transport), and add a confirmed `Discard & retake` control while recording/paused.

**Files touched:**
- `crates/aura-record/src/meter.rs`, `crates/aura-record/src/lib.rs`
- `crates/aura-audio/src/output.rs`
- `crates/aura-ui/src/record.rs`, `crates/aura-ui/src/edit.rs`

### 5.1 Existing Functions to Reuse (DO NOT Rewrite)

| Symbol | Location | Reuse for |
| :--- | :--- | :--- |
| `Meter`, `Level { peak, rms }` | `crates/aura-record/src/meter.rs` | Already leaves `peak` unclamped above `1.0` |
| `meter_fraction(peak)`, `format_level_db(peak)` | `crates/aura-ui/src/record.rs` | Exact dB-to-width mapping (`−60 dB..=0 dB`) |
| `State::abandon`, `State::start`, `pause_button`, `marker_button` | `crates/aura-ui/src/record.rs` | Deleting current take and immediately starting a fresh take |

### 5.2 Step 1 — Clip Latch in `aura-record`

1. In `crates/aura-record/src/meter.rs`:
   - Add `clipped: AtomicBool` to `Meter` (initialized `AtomicBool::new(false)`).
   - In `Meter::observe(&self, level: Level)`:
     ```rust
     if level.peak >= 1.0 {
         self.clipped.store(true, Ordering::Relaxed);
     }
     ```
   - Add methods on `Meter`:
     ```rust
     pub(crate) fn is_clipped(&self) -> bool {
         self.clipped.load(Ordering::Relaxed)
     }

     pub(crate) fn reset_clip(&self) {
         self.clipped.store(false, Ordering::Relaxed);
     }
     ```
2. In `crates/aura-record/src/lib.rs`:
   - Expose on `Recorder`:
     ```rust
     pub fn is_clipped(&self) -> bool { self.shared.meter.is_clipped() }
     pub fn reset_clip(&self) { self.shared.meter.reset_clip(); }
     ```

### 5.3 Step 2 — Output Peak Atomic in `aura-audio`

In `crates/aura-audio/src/output.rs`:
- Add `peak: Arc<AtomicU32>` to `Output` (initialized `0`).
- Inside `render_into(...)`, after applying `gain` to `dst_chunk`, compute `let mut block_peak = 0.0_f32; for &s in dst_chunk.iter() { block_peak = block_peak.max(s.abs()); }` and fold via `peak_atomic.fetch_max(block_peak.to_bits(), Ordering::Relaxed)`.
- Expose on `Output`:
  ```rust
  /// Read and clear the loudest output sample since the previous call (for Edit's meter).
  pub fn take_peak(&self) -> f32 {
      f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
  }
  ```

### 5.4 Step 3 — Shared Segmented Meter Bar & Fast Retake UI

1. **Shared helper `pub(crate) fn segmented_meter_bar(t: &Theme, peak: f32, peak_hold: f32, width: f32, height: f32) -> El`** in `crates/aura-ui/src/record.rs`:
   - Uses existing `meter_fraction(peak)` (`0.0..=1.0`, mapping `−60 dB..=0 dB`).
   - Zone split fractions on the `−60..=0 dB` scale:
     - **Green** (`t.ready`): `0.0..=0.80` (up to `−12 dB`)
     - **Amber** (`t.warning`): `0.80..=0.95` (`−12 dB` to `−3 dB`)
     - **Red** (`t.error`): `0.95..=1.00` (`−3 dB` to `0 dB`)
   - Draw a rounded track (`fill(t.hairline)`, `radius(radius::FULL)`, `clip_rounded(radius::FULL)`), draw up to 3 abutting rects clipped to `filled = meter_fraction(peak) * width`, plus a 2 px vertical peak-hold tick at `meter_fraction(peak_hold) * (width - 2.0)` in `t.text` when `peak_hold > 0.001`.
2. **Peak-hold decay & clip latch in `crates/aura-ui/src/record.rs`:**
   - Add to `record::State`:
     ```rust
     peak_hold: f32,
     peak_hold_until: f64,
     clipped: bool,
     retake_confirm_open: bool,
     ```
   - In `poll(state, now, tx)`:
     - If `state.level.peak >= state.peak_hold` → `state.peak_hold = state.level.peak; state.peak_hold_until = now + 1.2;`
     - Else if `now > state.peak_hold_until` → decay smoothly: `state.peak_hold *= 0.88;`
     - Sync `state.clipped |= recorder.is_clipped() || state.level.peak >= 1.0`.
   - Add `pub fn clear_clip(&mut self)` (sets `self.clipped = false`, `self.peak_hold = 0.0`, calls `recorder.reset_clip()`).
   - Render clickable `CLIP` pill (`key("record-clip-badge")`, `fill(t.error)`, white bold mono `"CLIP"`, `.on_press` → `state.clear_clip()`) beside the dB readout whenever `state.clipped` is `true` (in both idle `level_meter` and active `compact_level_meter`).
   - Add `Discard & retake` button (`key("record-retake")`) in `live_recording_body` controls row:
     - Pressing sets `state.retake_confirm_open = true`.
     - When `state.retake_confirm_open` is `true`, show an anchored popover (`popover(t, ...)`, anchored `"record-retake"`, `Side::Top`, `Align::End`) with `"Discard this take?"`, `"Keep"`, and `"Discard & retake"` (`fill(t.error)`, `color(t.on_signal)`).
     - `pub fn discard_and_retake(&mut self)`: closes confirmation, takes `self.take`, drops `take.writer`, deletes `take.path` via `fs::remove_file`, sets `self.status = Status::Idle`, resets `clipped`/`peak_hold`, and calls `self.start()`.
     - Note: `Esc` closes `retake_confirm_open` first if open, otherwise still stops and **keeps** the take (strictly preserving D-04!).
3. **Output level meter in Edit (`crates/aura-ui/src/edit.rs`):**
   - Add `output_peak: f32`, `output_peak_hold: f32`, `output_peak_hold_until: f64` to `edit::State`.
   - Update in `edit::poll`: read `output.take_peak()` when `Playback::Device(output)` is playing (decay to `0.0` when paused).
   - Render compact `OUT` + `record::segmented_meter_bar(t, state.output_peak, state.output_peak_hold, 84.0, 7.0)` in `transport_bar` just left of `Clip gain`.

### 5.5 Required Unit Tests (Slice 8)

1. `crates/aura-record/src/meter.rs`: `clip_latch_trips_at_full_scale_and_resets_cleanly`.
2. `crates/aura-ui/src/record.rs`:
   - `clip_badge_clears_on_reset_and_trips_at_unity`
   - `discard_and_retake_removes_partial_wav_and_resets_state`

---

## 6. Slice 9 — Pro Voice Cleanup (Presets, High-Pass, Voice Tone & Room-Tone Fill)

**Goal:** Add 1-click voice presets (*Podcast*, *Voiceover*, *Interview*, *Clean Room*), a High-Pass rumble filter (`60 / 80 / 100 Hz`), a 3-band Voice Tone (*Warmth / Presence / Air*), a 5 ms click-free edge ramp on `Edit::Silence`, and `Fill with room tone` inside `Silence ▾`.

**Files touched:**
- `crates/aura-dsp/src/biquad.rs`, `crates/aura-dsp/src/tone.rs` (new), `crates/aura-dsp/src/lib.rs`
- `crates/aura-doc/src/lib.rs`, `crates/aura-doc/src/project_file.rs`
- `crates/aura-ui/src/edit.rs`

### 6.1 Existing Functions to Reuse (DO NOT Rewrite)

| Symbol | Location | Reuse for |
| :--- | :--- | :--- |
| `Biquad` (`high_pass`, `process`, `from_coefficients`, `clamp_freq`) | `crates/aura-dsp/src/biquad.rs` | High-pass filter + new shelving/peaking EQ bands |
| `sanitize_sample`, `sanitize_amount` | `crates/aura-dsp/src/util.rs` | Input clamping & NaN safety |
| `CleanupSettings`, `apply_cleanup` | `crates/aura-dsp/src/lib.rs` | Processing pipeline order |
| `SPLICE_CROSSFADE_MS` (5 ms raised-cosine math) | `crates/aura-doc/src/lib.rs` | Reusing 5 ms fade ramp for `Edit::Silence` and `Edit::RoomTone` |
| `CleanupRecord` (`#[serde(default)]`) | `crates/aura-doc/src/project_file.rs` | Backward-compatible `.aura` persistence |
| `CleanupPass`, `CleanupDraft`, `cleanup_row`, `slider`, `segmented`, `silence_popover` | `crates/aura-ui/src/edit.rs` | Adding the two new Cleanup rows, Preset bar, and Room-Tone menu entry |

### 6.2 Step 1 — Extend `Biquad` & Add `tone.rs` in `aura-dsp`

1. In `crates/aura-dsp/src/biquad.rs`, add three standard RBJ Audio EQ Cookbook constructors (exact formulas, `f64` precision):
   - `pub(crate) fn low_shelf(sample_rate: f32, freq: f32, gain_db: f32, slope: f64) -> Self`
     - If `gain_db.abs() < 1e-4` or `clamp_freq` is `None`, return `Self::identity()`.
     - $A = 10^{\text{gain\_db}/40}$, $\omega_0 = 2\pi f / f_s$, $\alpha = \frac{\sin\omega_0}{2}\sqrt{(A + 1/A)(1/\text{slope} - 1) + 2}$, $\beta = 2\sqrt{A}\alpha$.
     - $b_0 = A((A+1) - (A-1)\cos\omega_0 + \beta)$, $b_1 = 2A((A-1) - (A+1)\cos\omega_0)$, $b_2 = A((A+1) - (A-1)\cos\omega_0 - \beta)$, $a_0 = (A+1) + (A-1)\cos\omega_0 + \beta$, $a_1 = -2((A-1) + (A+1)\cos\omega_0)$, $a_2 = (A+1) + (A-1)\cos\omega_0 - \beta$.
   - `pub(crate) fn peaking_eq(sample_rate: f32, freq: f32, gain_db: f32, q: f64) -> Self`
     - $A = 10^{\text{gain\_db}/40}$, $\alpha = \sin\omega_0 / (2 Q)$.
     - $b_0 = 1 + \alpha A$, $b_1 = -2\cos\omega_0$, $b_2 = 1 - \alpha A$, $a_0 = 1 + \alpha / A$, $a_1 = -2\cos\omega_0$, $a_2 = 1 - \alpha / A$.
   - `pub(crate) fn high_shelf(sample_rate: f32, freq: f32, gain_db: f32, slope: f64) -> Self`
     - $b_0 = A((A+1) + (A-1)\cos\omega_0 + \beta)$, $b_1 = -2A((A-1) + (A+1)\cos\omega_0)$, $b_2 = A((A+1) + (A-1)\cos\omega_0 - \beta)$, $a_0 = (A+1) - (A-1)\cos\omega_0 + \beta$, $a_1 = 2((A-1) - (A+1)\cos\omega_0)$, $a_2 = (A+1) - (A-1)\cos\omega_0 - \beta$.

2. Create `crates/aura-dsp/src/tone.rs` and export from `crates/aura-dsp/src/lib.rs`:
   ```rust
   pub const HIGH_PASS_CHOICES_HZ: [u16; 3] = [60, 80, 100];
   pub const DEFAULT_HIGH_PASS_HZ: u16 = 80;
   pub const TONE_MIN_DB: f32 = -6.0;
   pub const TONE_MAX_DB: f32 = 6.0;

   #[derive(Debug, Clone, Copy, PartialEq, Default)]
   pub struct ToneSettings {
       /// Low-shelf at 180 Hz (`-6.0..=6.0 dB`).
       pub warmth_db: f32,
       /// Peaking EQ at 3200 Hz, Q = 1.0 (`-6.0..=6.0 dB`).
       pub presence_db: f32,
       /// High-shelf at 9000 Hz (`-6.0..=6.0 dB`).
       pub air_db: f32,
   }

   /// Two cascaded 2nd-order Butterworth high-pass biquads (24 dB/oct, Q = 0.70710678)
   /// at `cutoff_hz` (clamped to `20.0..=300.0`). Pure silence stays bit-exact silence.
   pub fn high_pass(input: &[f32], sample_rate: u32, cutoff_hz: f32) -> Vec<f32>

   /// 3-band voice tone shaper (Warmth 180 Hz low-shelf, Presence 3.2 kHz peak, Air 9 kHz high-shelf).
   pub fn voice_tone(input: &[f32], sample_rate: u32, settings: ToneSettings) -> Vec<f32>
   ```
   - Add `pub high_pass_hz: Option<f32>` and `pub tone: Option<ToneSettings>` to `CleanupSettings` in `crates/aura-dsp/src/lib.rs`.
   - Update `CleanupSettings::is_empty()` to check both fields.
   - Update `apply_cleanup(...)` execution order:
     1. **`high_pass`** (runs FIRST so rumble doesn't confuse denoiser or leveler!)
     2. `noise_removal` (or AI model in `aura-doc::cleanup`)
     3. `de_hum`
     4. `de_ess`
     5. **`voice_tone`**
     6. `voice_leveler`
     7. `normalize_loudness`

   **Important:** In `crates/aura-doc/src/lib.rs`, check `cleanup(...)` / `production_cleanup_with(...)` because it runs `aura_ai` for noise removal and then calls the remaining `aura_dsp` passes! Run `aura_dsp::high_pass` **before** the `aura_ai` denoiser, and `aura_dsp::voice_tone` **after** `de_ess` and **before** `voice_leveler`.

### 6.3 Step 2 — Click-Free `Edit::Silence` & `Edit::RoomTone` in `aura-doc`

1. **Click-free `Edit::Silence`** in `crates/aura-doc/src/lib.rs`:
   - In `Edit::Silence { range }`: instead of hard-zeroing `r.start..r.end` directly:
     - Compute `fade = ((sample_rate as usize * SPLICE_CROSSFADE_MS) / 1000).min(r.len() / 2)`.
     - If `r.start > 0` and `fade > 0`, ramp `r.start..r.start + fade` down from `1.0` to `0.0` with raised cosine `0.5 * (1.0 + (PI * (i + 1) as f64 / (fade + 1) as f64).cos()) as f32`.
     - Zero interior `r.start + fade..r.end - fade`.
     - If `r.end < frames` and `fade > 0`, ramp `r.end - fade..r.end` up from `0.0` to `1.0` with raised cosine.
     - Note: if a tiny unit test has `r.len() <= 2` (like `mono(&[1.0, 2.0, 3.0, 4.0])`), `fade` becomes `0` so all existing `aura-doc` silence unit tests remain 100% green!

2. **New `Edit::RoomTone { range: Range }` variant** in `crates/aura-doc/src/lib.rs`:
   - Algorithm (`fill_room_tone(samples, channels, range, frames, sample_rate)`):
     - Clamp `r = clamp(range, frames)`. If `r.is_empty()` or `frames == 0`, return.
     - Find the quietest **non-zero** room-tone seed window of length `seed_len = ((sample_rate as usize) / 2).clamp(1, frames)` (0.5 s) across the take (sliding in 50 ms steps), picking the window with the lowest RMS that is strictly `> 1e-6` (skipping completely zeroed digital silence). If no window has RMS `> 1e-6`, fall back to `Edit::Silence` behavior.
     - Tile the seed window forward/backward (ping-pong mirror tiling so loop boundaries never click!) to cover `r.len()`.
     - Crossfade 5 ms raised-cosine at `r.start` and `r.end` into the surrounding take audio.
   - Add `RoomTone { range: RangeRecord }` to `EditRecord` in `crates/aura-doc/src/project_file.rs` (`#[serde(rename = "room_tone")]`) and optional `#[serde(default, skip_serializing_if = "Option::is_none")] high_pass_hz: Option<f32>` + `tone: Option<ToneRecord>` to `CleanupRecord`.

### 6.4 Step 3 — Cleanup Presets, High-Pass, Voice Tone & Room-Tone UI (`crates/aura-ui/src/edit.rs`)

1. **Cleanup Presets:**
   ```rust
   #[derive(Clone, Copy, Debug, PartialEq, Eq)]
   pub enum CleanupPreset {
       Podcast,
       Voiceover,
       Interview,
       CleanRoom,
   }
   ```
   Exact preset values (populating `CleanupDraft` in one click):
   - **Podcast:** `high_pass = 80 Hz`, `noise = −18 dB`, `de_hum = Off`, `de_ess = Off`, `tone = (+2, +3, +1 dB)`, `leveler = 40%`, `loudness = −16 LUFS`
   - **Voiceover:** `high_pass = 80 Hz`, `noise = −12 dB`, `de_hum = Off`, `de_ess = (6.5 kHz, 35)`, `tone = (+1, +2, +2 dB)`, `leveler = 30%`, `loudness = −16 LUFS`
   - **Interview:** `high_pass = 100 Hz`, `noise = −24 dB`, `de_hum = Auto`, `de_ess = Off`, `tone = (0, +3, 0 dB)`, `leveler = 60%`, `loudness = −16 LUFS`
   - **CleanRoom:** `high_pass = 60 Hz`, `noise = −14 dB`, `de_hum = Off`, `de_ess = Off`, `tone = Off`, `leveler = Off`, `loudness = −23 LUFS`
   - Render a `segmented` preset bar at the top of `cleanup_sheet` right below the `On device` chip. Clicking any preset calls `state.apply_cleanup_preset(preset)` and triggers the existing debounced 7 s Cleanup preview.

2. **New Cleanup Rows:**
   - Extend `CleanupPass` enum with `HighPass` and `Tone`.
   - Extend `CleanupDraft` with `high_pass_on: bool`, `high_pass_hz: f32`, `tone_on: bool`, `tone_warmth_db: f32`, `tone_presence_db: f32`, `tone_air_db: f32`.
   - Render `High-pass` row (segmented `60 Hz / 80 Hz / 100 Hz`) and `Voice tone` row (3 sliders: `Warmth`, `Presence`, `Air`, `−6..=+6 dB`, step `0.5 dB`) using existing `cleanup_row`, `segmented`, and `slider`.

3. **Room-Tone Fill in `silence_popover`:**
   - Add a `Fill with room tone` `menu_row` right below `Silence selection` (enabled when `state.selection` is non-empty).
   - Clicking closes `silence_menu`, commits `Edit::RoomTone { range }` via `state.commit(vec![Edit::RoomTone { range }], KEEP_VIEW)`, and shows Undo toast `"Filled {seconds:.1} s with room tone"`.

### 6.5 Required Unit Tests (Slice 9)

1. `crates/aura-dsp/src/tone.rs`:
   - `high_pass_attenuates_30hz_rumble_and_preserves_speech_band`
   - `voice_tone_boosts_warmth_presence_and_air_and_keeps_silence_silent`
2. `crates/aura-doc/src/lib.rs` & `project_file.rs`:
   - `silence_ramps_edges_on_long_selection_to_prevent_clicks`
   - `room_tone_fills_selection_with_quiet_ambient_floor`
   - `cleanup_high_pass_tone_and_room_tone_round_trip_in_project_file`
3. `crates/aura-ui/src/edit.rs`:
   - `cleanup_presets_populate_expected_draft_values`

---

## 7. Slice 10 — Export Delivery & Polish (Scope, Sample Rate, Chapters, Output Device & Theme)

**Goal:** Add `Scope` (`Whole take / Selection only`), `Sample rate` (`44.1 / 48 / 96 kHz`), `Copy chapters` / `Save .txt` from `Project::markers()`, an **Output device** picker in Edit's `···` menu, and a persisted **Appearance** (`System / Light / Dark`) switcher in both Record and Edit `···` menus.

**Files touched:**
- `crates/aura-audio/src/output.rs`, `crates/aura-audio/src/lib.rs`
- `crates/aura-ui/src/theme.rs`, `crates/aura-ui/src/app.rs`, `crates/aura-ui/src/record.rs`, `crates/aura-ui/src/edit.rs`

### 7.1 Existing Functions to Reuse (DO NOT Rewrite)

| Symbol | Location | Reuse for |
| :--- | :--- | :--- |
| `list_input_devices`, `sort_devices`, `InputDeviceInfo`, `open_device` | `crates/aura-record/src/lib.rs` | Exact blueprint for `list_output_devices` & `Output::open_device` in `aura-audio` |
| `aura_dsp::resample::{resample_to, scaled_len}` | `crates/aura-dsp/src/resample.rs` | Resampling exported WAV/FLAC to 44.1 / 48 / 96 kHz |
| `aura_ai::config::settings_dir()` | `crates/aura-ai/src/config.rs` | Storing `output-device.txt` and `theme.txt` beside `input-device.txt` and `denoise-backend.txt` |
| `rune::Tx::copy`, `rune::Tx::save_file` | `rune` | Copying YouTube chapters to clipboard & saving `.txt` with zero new crates |
| `Theme::of(dark)`, `initial_dark()` | `crates/aura-ui/src/theme.rs` | Light/Dark palettes already complete in `theme.rs`! |
| `export_form`, `spawn_export`, `overflow_menu`, `menu_popover` | `crates/aura-ui/src/edit.rs`, `record.rs` | Existing sheets and overflow menus |

### 7.2 Step 1 — Output Device Enumeration & Selection (`crates/aura-audio/src/output.rs`)

Mirror `crates/aura-record/src/lib.rs`:
```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub default_sample_rate: Option<u32>,
}

pub fn list_output_devices() -> Result<Vec<OutputDeviceInfo>, OutputError>
```
- Uses `cpal::default_host().output_devices()` + `default_output_device()`, sorts default first then case-insensitive name then id (exact same ordering as `aura-record`).
- Add `OutputError::OutputDevices(#[source] cpal::Error)` and `OutputError::DeviceNotFound { id: String }`.
- Add `Output::open_device(player: Player, device_id: &str) -> Result<Self, OutputError>` resolving `DeviceId::from_str(device_id)` + `host.device_by_id(&parsed)` and delegating to a shared `Self::from_device(player, device)`.
- Expose `pub fn device_id(&self) -> Option<&str>` and `pub fn device_name(&self) -> &str` on `Output`.
- Re-export `OutputDeviceInfo` and `list_output_devices` from `crates/aura-audio/src/lib.rs`.

### 7.3 Step 2 — Persisted Theme Preference (`crates/aura-ui/src/theme.rs` & `app.rs`)

1. In `crates/aura-ui/src/theme.rs`:
   - Add helpers:
     ```rust
     pub const THEME_FILE_NAME: &str = "theme.txt";

     /// Load persisted appearance: `Some(true)` = Dark, `Some(false)` = Light, `None` = System.
     pub fn load_saved_theme_from(path: &Path) -> Option<bool> {
         match std::fs::read_to_string(path).ok()?.trim() {
             "dark" => Some(true),
             "light" => Some(false),
             _ => None,
         }
     }

     pub fn save_theme_to(path: &Path, dark: Option<bool>) -> std::io::Result<()> {
         if let Some(parent) = path.parent() {
             std::fs::create_dir_all(parent)?;
         }
         let value = match dark {
             Some(true) => "dark",
             Some(false) => "light",
             None => "system",
         };
         std::fs::write(path, value)
     }
     ```
   - In `initial_dark()`: check CLI `--theme dark|light` first (CLI override always wins for tests/snapshots!), else if `!rune::is_headless()` load from `aura_ai::config::settings_dir().join(THEME_FILE_NAME)`.
2. In `crates/aura-ui/src/app.rs`:
   - Add `pub fn set_theme(&mut self, dark: Option<bool>)` on `app::State` that updates `self.dark = dark`, forwards to `record.set_dark(dark)` if on Record, and writes `theme.txt` when `!rune::is_headless()`.
   - Add `fn set_theme(&mut self, _dark: Option<bool>) {}` and `fn theme_choice(&self) -> Option<bool> { None }` on both `record::Host` and `edit::Host` traits (implemented by `app::State`).
3. In both `record.rs` (`menu_popover`) and `edit.rs` (`overflow_menu`):
   - Add an `Appearance` section with a 3-way `segmented(t, &["System", "Light", "Dark"], index, "Appearance", false, |s, i| { s.set_theme(match i { 1 => Some(false), 2 => Some(true), _ => None }); })`.

### 7.4 Step 3 — Export Scope, Sample Rate, Chapters & Output Device in `edit.rs`

1. **Export fields on `edit::State`:**
   ```rust
   /// `true` exports only the active selection; `false` exports the whole take.
   export_selection_only: bool,
   /// Target sample rate for export: `44_100`, `48_000`, or `96_000`.
   export_sample_rate: u32,
   /// Persisted output device ID (`output-device.txt`), or `None` for OS default.
   selected_output_device_id: Option<String>,
   /// Cached output devices loaded when the Edit `···` menu opens.
   output_devices: Vec<aura_audio::OutputDeviceInfo>,
   ```
   - On `open_export()`: reset `self.export_selection_only = false;` and `self.export_sample_rate = self.sample_rate.max(44_100);` (clamped to nearest of `[44_100, 48_000, 96_000]`).
2. **Export worker (`spawn_export`):**
   - Step A (Scope): If `export_selection_only`, slice `wav.samples` to `selection.start * ch..selection.end * ch`.
   - Step B (Loudness): Existing `normalize_loudness` if `export_loudness` is `Some` and not already applied.
   - Step C (Sample rate): If `wav.sample_rate != export_sample_rate`, resample each channel with `aura_dsp::resample::resample_to(&ch_buf, scaled_len(frames, wav.sample_rate, export_sample_rate))`.
   - Step D: Pass finished `Wav` to existing `aura_io::export(...)`.
3. **Export size estimate helper (pure, testable):**
   ```rust
   pub fn estimate_export_bytes(frames: usize, channels: u16, sample_rate: u32, target_rate: u32, format: ExportFormat) -> u64
   ```
   - Computes `out_frames = scaled_len(frames, sample_rate.max(1), target_rate.max(1))`:
     - `Wav(Pcm16)`: `44 + out_frames * channels * 2`
     - `Wav(F32)`: `68 + out_frames * channels * 4`
     - `Flac`: approx `(out_frames * channels * 2 * 55) / 100` (55% typical voice FLAC compression)
   - Format nicely (`"{:.1} MB"` or `"{:.0} KB"`) in `export_form` footer.
4. **YouTube / Podcast Chapters formatter (pure, testable):**
   ```rust
   /// Format project markers as YouTube / podcast chapters:
   /// - `MM:SS Label` for takes under 1 hour
   /// - `H:MM:SS Label` for takes 1 hour or longer
   pub fn format_youtube_chapters(markers: &[Marker], sample_rate: u32, total_frames: usize) -> String
   ```
   - In `export_form`, whenever `!state.markers().is_empty()`, render a compact `⚑ N Markers → Chapters` row with:
     - `Copy` button → calls `tx.copy(format_youtube_chapters(...))` and shows toast `"Copied N chapters to clipboard"`.
     - `Save .txt` button → calls `tx.save_file(FileDialogOptions::new().filter("Text", &["txt"]), ...)` and writes UTF-8 text to disk.
5. **Output Device Picker in Edit `···` (`overflow_menu`):**
   - When `open_menu` opens the Edit overflow menu, call `list_output_devices()` into `state.output_devices`.
   - Render an `Output device` section listing each device (green dot + check on active device). Clicking a device saves its ID to `settings_dir().join("output-device.txt")` and reopens `Playback::Device(Output::open_device(player, &id))` preserving the current playhead position and `monitor_muted` flag!

### 7.5 Required Unit Tests (Slice 10)

1. `crates/aura-ui/src/theme.rs`: `saved_theme_round_trips_dark_light_and_system`.
2. `crates/aura-ui/src/edit.rs`:
   - `format_youtube_chapters_uses_mmss_and_switches_to_hmmss_over_one_hour`
   - `export_selection_only_and_resample_writes_expected_frame_count_and_rate`
   - `estimate_export_bytes_matches_wav_and_flac_shapes`

---

## 8. Execution Order Summary

Implement strictly one slice at a time in this order:

1. **Slice 6** → `cargo fmt` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace`
2. **Slice 7** → `cargo fmt` + `cargo clippy` + `cargo test` + **launch `target/debug/aura-app.exe` check** (2-slice rule)
3. **Slice 8** → `cargo fmt` + `cargo clippy` + `cargo test`
4. **Slice 9** → `cargo fmt` + `cargo clippy` + `cargo test` + **launch `target/debug/aura-app.exe` check** (2-slice rule)
5. **Slice 10** → `cargo fmt` + `cargo clippy` + `cargo test` + **final `target/debug/aura-app.exe` launch check**


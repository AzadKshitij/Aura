//! Aura document model: project, immutable source, ordered edit list, undo/redo.
//!
//! The take (`aura_io::Wav`) is never mutated. [`Project::render`] clones the
//! source and applies the edit list in order to produce the current audio.
//!
//! ## Ranges
//!
//! Every range is a half-open frame range, `start..end` (end exclusive), measured
//! in frames of the buffer **as it exists when that edit runs** — that is, after
//! all earlier edits. [`Project::render`] clamps each range to the current frame
//! count:
//!
//! - A range that starts at or past the end, or whose end is before its start
//!   (inverted), collapses to an empty range and the edit is a **no-op**.
//! - An empty range (`start == end`) is a **no-op**.
//! - Deleting the whole take leaves an **empty take** (zero frames, same sample
//!   rate and channel count), never a panic.
//!
//! An empty source is legal: every edit is a no-op and [`Project::render`]
//! returns an empty take.
//!
//! ## Cleanup
//!
//! Cleanup passes **stack** (CLN-11, D-24). [`Project::push`] with an
//! [`Edit::Cleanup`] appends one pass; [`Project::render`] runs the passes in
//! order, so a second pass processes the first pass's output. Each pass is one
//! undo step, and [`Project::remove_last_cleanup`] removes the most recent one.
//! [`Project::set_cleanup`] remains the single-operation helper used by older
//! tests and by project migration: it replaces the first cleanup in place, or
//! appends when none exists; an all-off [`CleanupSettings`] removes it.
//!
//! Cleanup has no range: it processes the whole take as it exists when it runs.
//! [`Project::render`] deinterleaves each channel and cleans it at the project
//! sample rate: the High-Pass rumble filter runs first, then the registry's
//! default backend in [`aura_ai::registry`] removes broadband noise (CLN-04,
//! D-16), then [`aura_dsp::apply_cleanup`] runs the remaining passes (de-hum,
//! de-ess, voice tone, leveler, loudness). Channels are independent: a stereo
//! take is cleaned like two mono takes. An external backend that fails at run
//! time is replaced by the embedded model, and [`Project::render_reporting`]
//! reports it so the Cleanup row can say so (D-20). [`cleanup_wav`] exposes the
//! same pass over an already-rendered take for a stacked Apply or a sampled
//! preview.
//!
//! ## Project file (MOD-04)
//!
//! [`Project::save`] writes the edit list to a JSON `.aura` file next to the
//! take; [`Project::load`] re-reads the referenced WAV and rebuilds the project
//! with a clean history. The audio is not stored in the project file. See the
//! project file module for the schema, the version rule and the relative-path rule.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aura_dsp::{CleanupSettings, apply_cleanup_owned, high_pass};
use aura_io::Wav;

mod import;
mod project_file;
mod stages;

pub use import::{ImportError, Imported, import_audio, import_audio_limited};
pub use project_file::{FORMAT_ID, FORMAT_VERSION, ProjectError, read_origin};
pub use stages::{Cancelled, StageCache, StagedRender, cleanup_wav_staged};

/// The most committed states undo can step back through (MOD-05, EDT-28).
pub const UNDO_LIMIT: usize = 100;

/// A half-open frame range, `start..end`, with `end` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// First frame in the range.
    pub start: usize,
    /// Frame one past the last frame in the range.
    pub end: usize,
}

impl Range {
    /// Create a range from `start` to `end` (end exclusive).
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// Number of frames covered, saturating at zero for inverted ranges.
    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Whether the range covers no frames.
    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// One entry in the ordered edit list.
///
/// All values are self-contained: applying an edit never reads outside the
/// buffer it is given. Ranges are clamped as documented at the crate root.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Edit {
    /// Scale the samples in `range` by `db` decibels (`20·log10`).
    ///
    /// `db` is applied as a linear factor `10^(db/20)`. The result is not
    /// clipped; `0.0` dB is the identity.
    Gain { range: Range, db: f32 },
    /// Linear fade from silence to full gain across `range`.
    ///
    /// For a range of `N > 1` frames, frame `i` is multiplied by `i / (N - 1)`,
    /// so the first frame is silent and the last is unchanged. The midpoint of
    /// an odd-length range is exactly `0.5`. A single-frame range is left at
    /// full gain.
    FadeIn { range: Range },
    /// Linear fade from full gain to silence across `range`.
    ///
    /// For a range of `N > 1` frames, frame `i` is multiplied by
    /// `1 - i / (N - 1)`, so the first frame is unchanged and the last is
    /// silent. The midpoint of an odd-length range is exactly `0.5`. A
    /// single-frame range is silenced.
    FadeOut { range: Range },
    /// Scale `range` so its absolute peak equals `target`, a linear amplitude.
    ///
    /// `target` is clamped to be non-negative. A silent range has no peak to
    /// scale and is a no-op, so no division by zero occurs.
    Normalize { range: Range, target: f32 },
    /// Replace `range` with silence (zero samples), keeping its length.
    ///
    /// On a selection long enough to hold a 5 ms raised-cosine ramp the edges
    /// fade out and back in so the cut never clicks; the interior is exactly
    /// zero. A take-edge range skips the ramp at that end, and a range shorter
    /// than two ramp frames is hard-zeroed.
    Silence { range: Range },
    /// Fill `range` with a tiled room tone taken from the quietest part of the
    /// take, crossfaded into the surrounding audio (Slice 9).
    ///
    /// The seed is the quietest non-silent 0.5 s window in the take, mirrored
    /// (ping-pong) so loop boundaries never click. A take with no non-silent
    /// window falls back to [`Edit::Silence`] behaviour.
    RoomTone { range: Range },
    /// Run one cleanup operation over the whole take (CLN-03..CLN-11).
    ///
    /// Cleanup has no range. [`Project::set_cleanup`] keeps at most one such
    /// entry: a later call replaces the settings in place instead of stacking a
    /// second operation, and an all-off [`CleanupSettings`] removes it.
    ///
    /// The DSP is mono, so each channel is cleaned independently (see the crate
    /// docs). Length is preserved and pure silence stays silent.
    Cleanup { settings: CleanupSettings },
    /// Remove `range` and ripple: later audio moves left to close the gap.
    Delete { range: Range },
}

/// A render's audio plus any denoiser backend that failed and was replaced by
/// the embedded model (D-20).
#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    /// The rendered audio.
    pub wav: Wav,
    /// `(backend name, error message)` for each backend that failed, in the
    /// order it was tried. Empty when every backend that ran succeeded.
    pub failures: Vec<(&'static str, String)>,
}

/// A render's audio, shared, plus the denoiser fallbacks, as [`Project::render_shared_reporting`]
/// returns it. The audio is the project's own source when nothing was edited.
#[derive(Debug, Clone)]
pub struct SharedRender {
    /// The rendered audio.
    pub wav: Arc<Wav>,
    /// `(backend name, error message)` for each backend that failed, as in [`Rendered`].
    pub failures: Vec<(&'static str, String)>,
}

/// A summary of a project's identity and take format, cheap to copy for a UI.
#[derive(Debug, Clone)]
pub struct ProjectInfo {
    /// The original imported file, when the take came from an import.
    pub origin: Option<PathBuf>,
    /// Sample rate of the take, in Hz.
    pub sample_rate: u32,
    /// Channel count of the take.
    pub channels: u16,
    /// Number of sample frames.
    pub frames: u64,
}

/// A named bookmark on the timeline, measured in frames of the current rendered take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    /// Position in frames of the rendered take.
    pub frame: usize,
    /// Human-readable label shown on the ruler (e.g. `"Marker 1"` or `"Retake here"`).
    pub label: String,
}

/// Snapshot stored in the undo/redo stacks (edit list + markers; audio is never copied).
#[derive(Debug, Clone)]
struct Snapshot {
    edits: Vec<Edit>,
    markers: Vec<Marker>,
}

/// The in-memory project: source take, edit list, markers, and undo/redo history.
///
/// Undo and redo store edit-list + marker snapshots; audio is never copied into history.
///
/// The source is shared behind an `Arc` and never changes, so cloning a project copies the edit
/// list and markers, not the audio, and an unedited project renders to the source itself
/// ([`Project::render_shared`]).
#[derive(Debug, Clone)]
pub struct Project {
    source: Arc<Wav>,
    origin: Option<PathBuf>,
    edits: Vec<Edit>,
    markers: Vec<Marker>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

impl Project {
    /// Create a project over `source`, with an empty edit list, markers and history.
    pub fn new(source: Wav) -> Self {
        Self::from_shared(Arc::new(source))
    }

    /// Create a project over a source that is already shared, without copying it.
    pub fn from_shared(source: Arc<Wav>) -> Self {
        Self {
            source,
            origin: None,
            edits: Vec::new(),
            markers: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    /// The immutable source take.
    pub fn source(&self) -> &Wav {
        &self.source
    }

    /// The immutable source take, shared.
    pub fn source_arc(&self) -> &Arc<Wav> {
        &self.source
    }

    /// The original imported file, if this project came from an import.
    pub fn origin(&self) -> Option<&Path> {
        self.origin.as_deref()
    }

    /// Record the original imported file this project was created from.
    pub fn with_origin(mut self, origin: impl Into<PathBuf>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    /// Install initial markers (e.g. dropped during recording) without recording undo history.
    pub fn with_markers(mut self, mut markers: Vec<Marker>) -> Self {
        markers.sort_by_key(|marker| marker.frame);
        self.markers = markers;
        self
    }

    /// Timeline markers sorted by frame position.
    pub fn markers(&self) -> &[Marker] {
        &self.markers
    }

    /// Current rendered length in frames without running DSP.
    pub fn rendered_frames(&self) -> usize {
        let mut frames = self.source.frames();
        for edit in &self.edits {
            if let Edit::Delete { range } = *edit {
                frames -= clamp(range, frames).len();
            }
        }
        frames
    }

    /// Add a marker at `frame` (clamped to the current rendered length), recording one undo step.
    /// Returns the sorted index of the newly inserted marker, or `None` when a marker already
    /// sits at that frame (no undo step is recorded then).
    ///
    /// A blank label becomes the next unused `"Marker N"`. Existing labels never change, so a
    /// marker keeps its name when earlier ones are added around it.
    pub fn add_marker(&mut self, frame: usize, label: impl Into<String>) -> Option<usize> {
        let clamped = frame.min(self.rendered_frames());
        if self.markers.iter().any(|marker| marker.frame == clamped) {
            return None;
        }
        let label = sanitize_marker_label(label.into(), &self.markers);
        self.record_undo();
        let insert_at = self
            .markers
            .partition_point(|marker| marker.frame <= clamped);
        self.markers.insert(
            insert_at,
            Marker {
                frame: clamped,
                label,
            },
        );
        self.redo.clear();
        Some(insert_at)
    }

    /// Rename the marker at `index`. Returns whether the label changed.
    pub fn rename_marker(&mut self, index: usize, label: impl Into<String>) -> bool {
        let Some(current) = self.markers.get(index) else {
            return false;
        };
        let next = sanitize_marker_label(label.into(), &self.markers);
        if current.label == next {
            return false;
        }
        self.record_undo();
        self.markers[index].label = next;
        self.redo.clear();
        true
    }

    /// Remove the marker at `index`, recording one undo step. Returns whether one was removed.
    pub fn remove_marker(&mut self, index: usize) -> bool {
        if index >= self.markers.len() {
            return false;
        }
        self.record_undo();
        self.markers.remove(index);
        self.redo.clear();
        true
    }

    /// Remove every marker whose index is in `indices` as one undo step, so a multi-select
    /// delete is undone in one go. Out-of-range and repeated indices are ignored. Returns how
    /// many were removed; with none removed no undo step is recorded.
    pub fn remove_markers(&mut self, indices: &[usize]) -> usize {
        let mut doomed: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|index| *index < self.markers.len())
            .collect();
        doomed.sort_unstable();
        doomed.dedup();
        if doomed.is_empty() {
            return 0;
        }
        self.record_undo();
        for index in doomed.iter().rev() {
            self.markers.remove(*index);
        }
        self.redo.clear();
        doomed.len()
    }

    /// A cheap summary of the project's origin and take format.
    pub fn info(&self) -> ProjectInfo {
        ProjectInfo {
            origin: self.origin.clone(),
            sample_rate: self.source.sample_rate,
            channels: self.source.channels,
            frames: self.source.frames() as u64,
        }
    }

    /// Sample rate of the take, in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.source.sample_rate
    }

    /// Channel count of the take.
    pub fn channels(&self) -> u16 {
        self.source.channels
    }

    /// The ordered edit list.
    pub fn edits(&self) -> &[Edit] {
        &self.edits
    }

    /// Commit `edit`, saving the previous list for undo and clearing redo.
    pub fn push(&mut self, edit: Edit) {
        self.push_group(std::slice::from_ref(&edit));
    }

    /// Commit several edits as **one undo step** (EDT-12): one snapshot covers the whole
    /// group, so a single [`Project::undo`] restores the list from before the first edit.
    ///
    /// An empty group is a no-op. The 100-state cap applies to snapshots, not edits, so a
    /// group counts once no matter how many entries it appends. Ripple deletes shift
    /// downstream markers left and drop markers inside removed regions.
    pub fn push_group(&mut self, edits: &[Edit]) {
        if edits.is_empty() {
            return;
        }
        let mut frames = self.rendered_frames();
        self.record_undo();
        for edit in edits {
            if let Edit::Delete { range } = *edit {
                let r = clamp(range, frames);
                if !r.is_empty() {
                    remap_markers_for_delete(&mut self.markers, r);
                    frames -= r.len();
                }
            }
        }
        self.edits.extend_from_slice(edits);
        self.redo.clear();
    }

    /// Set the project's cleanup operation (CLN-10, CLN-11, D-05).
    ///
    /// This is the single-operation helper kept for the existing tests and for
    /// project migration. The app itself **appends** passes with [`Project::push`]
    /// so they stack (D-24).
    ///
    /// - If the edit list already holds an [`Edit::Cleanup`], its settings are
    ///   **replaced in place**, keeping the same index in the ordered list, so a
    ///   cleanup between two other edits stays between them.
    /// - Otherwise the cleanup is appended to the list.
    /// - All-off [`CleanupSettings`] (see [`CleanupSettings::is_empty`]) **removes**
    ///   the cleanup operation instead of adding one. Removing nothing is a no-op.
    ///
    /// Each call that changes the list is **one undo step**, including a replace
    /// and a remove, so one [`Project::undo`] restores the previous settings (or
    /// the removed operation) exactly. Setting settings equal to the current ones
    /// changes nothing and records no history. The 100-state cap is unchanged.
    pub fn set_cleanup(&mut self, settings: CleanupSettings) {
        let existing = self
            .edits
            .iter()
            .position(|edit| matches!(edit, Edit::Cleanup { .. }));

        let Some(index) = existing else {
            if settings.is_empty() {
                return;
            }
            self.push(Edit::Cleanup { settings });
            return;
        };

        let current = match self.edits[index] {
            Edit::Cleanup { settings } => settings,
            _ => unreachable!("position matched a Cleanup edit"),
        };
        if current == settings {
            return;
        }

        self.record_undo();
        if settings.is_empty() {
            self.edits.remove(index);
        } else {
            self.edits[index] = Edit::Cleanup { settings };
        }
        self.redo.clear();
    }

    /// Remove the most recently appended Cleanup pass, as one undo step (CLN-11,
    /// D-24). Earlier passes stay in order. Returns whether a pass was removed.
    pub fn remove_last_cleanup(&mut self) -> bool {
        let Some(index) = self
            .edits
            .iter()
            .rposition(|edit| matches!(edit, Edit::Cleanup { .. }))
        else {
            return false;
        };
        self.record_undo();
        self.edits.remove(index);
        self.redo.clear();
        true
    }

    /// Whether there is a state to undo.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether there is a state to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Step back one committed state. Returns `false` (a no-op) when empty.
    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo.pop() else {
            return false;
        };
        let current = Snapshot {
            edits: std::mem::replace(&mut self.edits, previous.edits),
            markers: std::mem::replace(&mut self.markers, previous.markers),
        };
        self.redo.push(current);
        true
    }

    /// Step forward one undone state. Returns `false` (a no-op) when empty.
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        let current = Snapshot {
            edits: std::mem::replace(&mut self.edits, next.edits),
            markers: std::mem::replace(&mut self.markers, next.markers),
        };
        self.undo.push(current);
        true
    }

    /// Render the current audio by applying the edit list to a copy of the source.
    ///
    /// A Cleanup edit is applied to each channel independently: deinterleave, run
    /// the model noise pass then the remaining DSP passes at the project sample
    /// rate, reinterleave.
    pub fn render(&self) -> Wav {
        self.render_reporting().wav
    }

    /// Render like [`render`](Self::render), as a shared take.
    ///
    /// An unedited project returns its own source, so no audio is copied; an edited one renders
    /// into a new buffer. Prefer this wherever the result is only read (playback, the editor's
    /// cached take): the output is identical to [`render`](Self::render) either way.
    pub fn render_shared(&self) -> Arc<Wav> {
        self.render_shared_reporting().wav
    }

    /// [`render_shared`](Self::render_shared) with the denoiser fallbacks that
    /// [`render_reporting`](Self::render_reporting) reports.
    pub fn render_shared_reporting(&self) -> SharedRender {
        if self.edits.is_empty() {
            return SharedRender {
                wav: Arc::clone(&self.source),
                failures: Vec::new(),
            };
        }
        let Rendered { wav, failures } = self.render_reporting();
        SharedRender {
            wav: Arc::new(wav),
            failures,
        }
    }

    /// Render like [`render`](Self::render), and report every denoiser backend
    /// that failed and was replaced by the embedded model (D-20).
    ///
    /// The audio is always usable: a backend that fails or crashes while running
    /// is listed in [`Rendered::failures`] and the embedded model's output is used
    /// instead. A backend whose files are missing never reaches the registry, so
    /// it produces no failure entry; the Cleanup sheet marks it as not installed.
    pub fn render_reporting(&self) -> Rendered {
        self.render_with(aura_ai::registry())
    }

    /// Render with an explicit registry, so a test can prove the fallback report
    /// without changing the process-wide selection (D-20).
    fn render_with(&self, registry: &aura_ai::ModelRegistry) -> Rendered {
        let channels = usize::from(self.source.channels);
        let mut samples = self.source.samples.clone();
        let mut failures = Vec::new();
        for edit in &self.edits {
            apply(
                edit,
                &mut samples,
                channels,
                self.source.sample_rate,
                registry,
                &mut failures,
            );
        }
        Rendered {
            wav: Wav {
                sample_rate: self.source.sample_rate,
                channels: self.source.channels,
                samples,
            },
            failures,
        }
    }

    /// Snapshot the current edit list and markers for undo, honouring the 100-state cap.
    fn record_undo(&mut self) {
        if self.undo.len() == UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push(Snapshot {
            edits: self.edits.clone(),
            markers: self.markers.clone(),
        });
    }
}

/// Normalize a marker label: trim whitespace, cap at 60 chars, fall back to the next unused
/// `"Marker N"` among `existing`.
fn sanitize_marker_label(raw: String, existing: &[Marker]) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        let highest = existing
            .iter()
            .filter_map(|marker| marker.label.strip_prefix("Marker "))
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .filter_map(|digits| digits.parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        format!("Marker {}", highest + 1)
    } else {
        trimmed.chars().take(60).collect()
    }
}

/// Shift downstream markers left when `r` is ripple-deleted, dropping any markers strictly
/// inside the removed span `(r.start, r.end)`.
fn remap_markers_for_delete(markers: &mut Vec<Marker>, r: Range) {
    let removed = r.len();
    if removed == 0 {
        return;
    }
    markers.retain_mut(|marker| {
        if marker.frame <= r.start {
            true
        } else if marker.frame >= r.end {
            marker.frame -= removed;
            true
        } else {
            false
        }
    });
    // A marker on each edge of the cut lands on the same frame; keep the earlier one.
    markers.dedup_by_key(|marker| marker.frame);
}

/// Run one cleanup pass over an already-rendered take, without re-applying the
/// edit list. This is the same pass [`Project::render`] runs for an appended
/// [`Edit::Cleanup`], exposed so the Cleanup sheet can preview a short sample and
/// apply a stacked pass to the current render (CLN-08, CLN-10, D-24).
pub fn cleanup_wav(wav: &Wav, settings: CleanupSettings) -> Rendered {
    let mut samples = wav.samples.clone();
    let mut failures = Vec::new();
    cleanup(
        &mut samples,
        usize::from(wav.channels),
        wav.sample_rate,
        &settings,
        aura_ai::registry(),
        &mut failures,
    );
    Rendered {
        wav: Wav {
            sample_rate: wav.sample_rate,
            channels: wav.channels,
            samples,
        },
        failures,
    }
}

/// Clamp a range to `frames`; an inverted or out-of-bounds range becomes empty.
fn clamp(range: Range, frames: usize) -> Range {
    let start = range.start.min(frames);
    let end = range.end.min(frames);
    if end <= start {
        Range::new(start, start)
    } else {
        Range::new(start, end)
    }
}

/// Apply one edit to an interleaved sample buffer, recording any denoiser
/// fallback in `failures` (D-20).
fn apply(
    edit: &Edit,
    samples: &mut Vec<f32>,
    channels: usize,
    sample_rate: u32,
    registry: &aura_ai::ModelRegistry,
    failures: &mut Vec<(&'static str, String)>,
) {
    if channels == 0 {
        return;
    }
    let frames = samples.len() / channels;
    match *edit {
        Edit::Gain { range, db } => {
            let r = clamp(range, frames);
            let factor = 10.0_f32.powf(db / 20.0);
            for frame in r.start..r.end {
                let base = frame * channels;
                for sample in &mut samples[base..base + channels] {
                    *sample *= factor;
                }
            }
        }
        Edit::FadeIn { range } => fade(samples, channels, range, frames, true),
        Edit::FadeOut { range } => fade(samples, channels, range, frames, false),
        Edit::Normalize { range, target } => {
            normalize(samples, channels, range, frames, target);
        }
        Edit::Silence { range } => fill_silence(samples, channels, range, frames, sample_rate),
        Edit::RoomTone { range } => fill_room_tone(samples, channels, range, frames, sample_rate),
        Edit::Cleanup { settings } => cleanup(
            samples,
            channels,
            sample_rate,
            &settings,
            registry,
            failures,
        ),
        Edit::Delete { range } => {
            delete_with_crossfade(samples, channels, range, frames, sample_rate);
        }
    }
}

/// Duration of the automatic splice crossfade on interior ripple deletes, in ms.
const SPLICE_CROSSFADE_MS: usize = 5;

/// The raised-cosine fade length for a range of `len` frames: the 5 ms splice
/// window, never more than half the range.
fn edge_fade_frames(sample_rate: u32, len: usize) -> usize {
    let fade = (sample_rate as usize).saturating_mul(SPLICE_CROSSFADE_MS) / 1_000;
    fade.min(len / 2)
}

/// Raised-cosine ramp from `1.0` down to `0.0` (`0.5 · (1 + cos)`, sample `offset`).
fn ramp_down(offset: usize, fade: usize) -> f32 {
    let phase = std::f64::consts::PI * (offset + 1) as f64 / (fade + 1) as f64;
    (0.5 * (1.0 + phase.cos())) as f32
}

/// Raised-cosine ramp from `0.0` up to `1.0` (`0.5 · (1 − cos)`, sample `offset`).
fn ramp_up(offset: usize, fade: usize) -> f32 {
    let phase = std::f64::consts::PI * (offset + 1) as f64 / (fade + 1) as f64;
    (0.5 * (1.0 - phase.cos())) as f32
}

/// Zero `range` with 5 ms raised-cosine edges so the transition never clicks.
///
/// The interior is exactly zero. A range that starts at frame 0 (or ends at the
/// last frame) has nothing outside it to fade into, so that edge is skipped, and
/// a range shorter than two ramp frames is hard-zeroed exactly as before, which
/// keeps tiny buffers and short selections byte-identical to the old behaviour.
fn fill_silence(
    samples: &mut [f32],
    channels: usize,
    range: Range,
    frames: usize,
    sample_rate: u32,
) {
    let r = clamp(range, frames);
    if r.is_empty() {
        return;
    }
    let fade = edge_fade_frames(sample_rate, r.len());
    if fade < 2 {
        for frame in r.start..r.end {
            let base = frame * channels;
            samples[base..base + channels].fill(0.0);
        }
        return;
    }

    let fade_out = r.start > 0;
    let fade_in = r.end < frames;
    let zero_start = if fade_out { r.start + fade } else { r.start };
    let zero_end = if fade_in { r.end - fade } else { r.end };
    for frame in zero_start..zero_end {
        let base = frame * channels;
        samples[base..base + channels].fill(0.0);
    }
    if fade_out {
        for offset in 0..fade {
            let gain = ramp_down(offset, fade);
            let base = (r.start + offset) * channels;
            for sample in &mut samples[base..base + channels] {
                *sample *= gain;
            }
        }
    }
    if fade_in {
        for offset in 0..fade {
            let gain = ramp_up(offset, fade);
            let base = (r.end - fade + offset) * channels;
            for sample in &mut samples[base..base + channels] {
                *sample *= gain;
            }
        }
    }
}

/// Fill `range` with a room tone borrowed from the take's quietest window.
///
/// The seed is the quietest 0.5 s window whose RMS is above `1e-6` (digital
/// silence is never borrowed), scanned in 50 ms steps. It is tiled with a
/// ping-pong mirror so every loop boundary continues the same waveform, and both
/// edges get a 5 ms raised-cosine crossfade into the surrounding audio. A take
/// with no non-silent window falls back to [`fill_silence`]'s behaviour.
fn fill_room_tone(
    samples: &mut [f32],
    channels: usize,
    range: Range,
    frames: usize,
    sample_rate: u32,
) {
    let r = clamp(range, frames);
    if r.is_empty() || frames == 0 {
        return;
    }
    let seed_len = ((sample_rate as usize) / 2).clamp(1, frames);
    let step = ((sample_rate as usize) / 20).max(1);
    let Some(seed_start) = quietest_window(samples, channels, frames, seed_len, step) else {
        fill_silence(samples, channels, r, frames, sample_rate);
        return;
    };

    let fade = edge_fade_frames(sample_rate, r.len());
    let period = seed_len.saturating_mul(2).max(1);
    // Every channel reads the seed before any sample of the range is written, so
    // a seed window inside the selection still yields the same source audio.
    let seeds: Vec<Vec<f32>> = (0..channels)
        .map(|channel| {
            (0..seed_len)
                .map(|offset| samples[(seed_start + offset) * channels + channel])
                .collect()
        })
        .collect();

    for (channel, seed) in seeds.iter().enumerate() {
        for offset in 0..r.len() {
            let wrapped = offset % period;
            let mirrored = if wrapped < seed_len {
                seed[wrapped]
            } else {
                seed[period - 1 - wrapped]
            };
            let weight = fill_weight(offset, r, frames, fade);
            let index = (r.start + offset) * channels + channel;
            let original = samples[index];
            samples[index] = original * (1.0 - weight) + mirrored * weight;
        }
    }
}

/// How much room tone to mix in at `offset`: ramp up at an interior start, full
/// level in the middle, ramp back down at an interior end.
fn fill_weight(offset: usize, r: Range, frames: usize, fade: usize) -> f32 {
    if fade < 2 {
        return 1.0;
    }
    if r.start > 0 && offset < fade {
        return ramp_up(offset, fade);
    }
    let len = r.len();
    if r.end < frames && offset + fade >= len {
        return ramp_down(offset - (len - fade), fade);
    }
    1.0
}

/// The quietest `seed_len`-frame window above digital silence, scanned in `step`
/// frames. Returns its first frame, or `None` when every window is silent.
fn quietest_window(
    samples: &[f32],
    channels: usize,
    frames: usize,
    seed_len: usize,
    step: usize,
) -> Option<usize> {
    if seed_len == 0 || seed_len > frames || channels == 0 {
        return None;
    }
    let mut best: Option<(f64, usize)> = None;
    let mut start = 0;
    while start + seed_len <= frames {
        let base = start * channels;
        let end = base + seed_len * channels;
        let mut energy = 0.0_f64;
        for &sample in &samples[base..end] {
            let value = if sample.is_finite() {
                f64::from(sample)
            } else {
                0.0
            };
            energy += value * value;
        }
        let rms = (energy / (seed_len * channels) as f64).sqrt();
        if rms > 1e-6 && best.is_none_or(|(lowest, _)| rms < lowest) {
            best = Some((rms, start));
        }
        start += step;
    }
    best.map(|(_, start)| start)
}

/// Remove `range` and ripple, applying a 5 ms raised-cosine crossfade across
/// interior splice boundaries so cuts never pop.
///
/// The outgoing tail `r.start..r.start + fade` (the natural continuation of
/// `r.start - 1`) is blended into the incoming audio `r.end..r.end + fade`
/// before draining `r.start..r.end`. Cuts at the very start or end of a take
/// (such as trims) and tiny buffers shorter than the crossfade window drain
/// verbatim without smudging endpoints.
fn delete_with_crossfade(
    samples: &mut Vec<f32>,
    channels: usize,
    range: Range,
    frames: usize,
    sample_rate: u32,
) {
    let r = clamp(range, frames);
    if r.is_empty() {
        return;
    }

    let fade_frames = (sample_rate as usize).saturating_mul(SPLICE_CROSSFADE_MS) / 1_000;
    let is_interior = r.start > 0 && r.end < frames;
    if is_interior
        && fade_frames >= 2
        && r.start >= fade_frames
        && r.len() >= fade_frames
        && frames - r.end >= fade_frames
    {
        for offset in 0..fade_frames {
            let t = (offset + 1) as f32 / (fade_frames + 1) as f32;
            let w_in = 0.5 - 0.5 * (std::f32::consts::PI * t).cos();
            let w_out = 1.0 - w_in;
            let out_base = (r.start + offset) * channels;
            let in_base = (r.end + offset) * channels;
            for ch in 0..channels {
                let outgoing = samples[out_base + ch];
                let incoming = samples[in_base + ch];
                samples[in_base + ch] = w_out * outgoing + w_in * incoming;
            }
        }
    }

    samples.drain(r.start * channels..r.end * channels);
}

/// Clean each channel independently: deinterleave, run the model noise pass then
/// the remaining DSP passes, reinterleave (CLN-04, D-16).
///
/// A backend that fails falls back to the embedded model inside the registry;
/// the failure is recorded in `failures` once per backend, not once per channel
/// (D-20).
///
/// A mono take is moved out of `samples` and back, not copied, and the passes
/// consume their input, so a whole-take cleanup holds a small number of buffers
/// rather than seven (D-37, slice 17B).
fn cleanup(
    samples: &mut Vec<f32>,
    channels: usize,
    sample_rate: u32,
    settings: &CleanupSettings,
    registry: &aura_ai::ModelRegistry,
    failures: &mut Vec<(&'static str, String)>,
) {
    if channels == 0 || settings.is_empty() {
        return;
    }
    let frames = samples.len() / channels;
    for index in 0..channels {
        let mut channel: Vec<f32> = if channels == 1 {
            std::mem::take(samples)
        } else {
            samples
                .iter()
                .skip(index)
                .step_by(channels)
                .copied()
                .collect()
        };
        // Slice 9: the rumble filter runs before the denoiser, so the model never
        // has to model low-frequency thumps as noise.
        if let Some(cutoff_hz) = settings.high_pass_hz {
            channel = high_pass(&channel, sample_rate, cutoff_hz);
        }
        // The app's noise path is the registry's default backend; a failed
        // external backend falls back to the embedded model here. aura-dsp stays
        // the DSP-only fallback and runs with noise removal disabled.
        if let Some(db) = settings.noise_removal {
            let run = registry.run(&channel, sample_rate, db);
            for (name, error) in &run.failures {
                if !failures.iter().any(|(seen, _)| seen == name) {
                    failures.push((*name, error.to_string()));
                }
            }
            channel = run.samples;
        }
        let rest = CleanupSettings {
            noise_removal: None,
            high_pass_hz: None,
            ..*settings
        };
        let mut cleaned = apply_cleanup_owned(channel, sample_rate, &rest);
        // Cleanup preserves length; pinning it keeps a future change harmless.
        cleaned.resize(frames, 0.0);
        if channels == 1 {
            *samples = cleaned;
        } else {
            for (frame, value) in cleaned.iter().enumerate() {
                samples[frame * channels + index] = *value;
            }
        }
    }
}

/// Apply a linear fade across `range`.
fn fade(samples: &mut [f32], channels: usize, range: Range, frames: usize, fade_in: bool) {
    let r = clamp(range, frames);
    let len = r.end - r.start;
    if len == 0 {
        return;
    }
    for offset in 0..len {
        // A single frame has no span to interpolate; fade-in keeps it at full
        // gain, fade-out silences it.
        let t = if len == 1 {
            1.0
        } else {
            offset as f32 / (len - 1) as f32
        };
        let gain = if fade_in { t } else { 1.0 - t };
        let base = (r.start + offset) * channels;
        for sample in &mut samples[base..base + channels] {
            *sample *= gain;
        }
    }
}

/// Scale `range` so its absolute peak equals `target`; silence is a no-op.
fn normalize(samples: &mut [f32], channels: usize, range: Range, frames: usize, target: f32) {
    let r = clamp(range, frames);
    if r.is_empty() {
        return;
    }
    let mut peak = 0.0_f32;
    for frame in r.start..r.end {
        let base = frame * channels;
        for &sample in &samples[base..base + channels] {
            peak = peak.max(sample.abs());
        }
    }
    if peak <= 0.0 {
        return;
    }
    let gain = target.max(0.0) / peak;
    for frame in r.start..r.end {
        let base = frame * channels;
        for sample in &mut samples[base..base + channels] {
            *sample *= gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono(samples: &[f32]) -> Project {
        Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: samples.to_vec(),
        })
    }

    fn rendered(project: &Project) -> Vec<f32> {
        project.render().samples
    }

    fn assert_close(actual: f32, expected: f32, tolerance: f32) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "expected {expected}, got {actual} (tolerance {tolerance})"
        );
    }

    // Slice 17: the source is shared, never copied, until an edit needs a new buffer.

    #[test]
    fn cloning_a_project_shares_the_source_audio() {
        let project = mono(&[0.1, 0.2, 0.3]);
        let clone = project.clone();
        assert!(Arc::ptr_eq(project.source_arc(), clone.source_arc()));
    }

    #[test]
    fn an_unedited_render_is_the_source_itself() {
        let project = mono(&[0.1, -0.2, 0.3, -0.4]);
        let shared = project.render_shared();
        assert!(Arc::ptr_eq(&shared, project.source_arc()), "no copy made");
        assert_eq!(shared.samples, project.render().samples);
        assert!(project.render_shared_reporting().failures.is_empty());
    }

    #[test]
    fn an_edited_render_is_a_new_buffer_that_matches_render() {
        let source = [0.1, -0.2, 0.3, -0.4];
        let mut project = mono(&source);
        project.push(Edit::Gain {
            range: Range::new(0, 4),
            db: 6.0,
        });
        let shared = project.render_shared();
        assert!(!Arc::ptr_eq(&shared, project.source_arc()));
        assert_eq!(shared.samples, project.render().samples);
        // The source is untouched, so undoing the edit shares it again.
        assert_eq!(project.source().samples, source);
        assert!(project.undo());
        assert!(Arc::ptr_eq(&project.render_shared(), project.source_arc()));
    }

    #[test]
    fn editing_a_clone_leaves_the_original_alone() {
        let original = mono(&[0.5, 0.5, 0.5, 0.5]);
        let mut edited = original.clone();
        edited.push(Edit::Silence {
            range: Range::new(0, 4),
        });
        assert_eq!(rendered(&original), vec![0.5; 4]);
        assert_ne!(rendered(&edited), vec![0.5; 4]);
    }

    #[test]
    fn gain_scales_uniformly() {
        let source = [0.1, -0.2, 0.3, -0.4];
        let mut project = mono(&source);
        project.push(Edit::Gain {
            range: Range::new(0, 4),
            db: 3.0,
        });
        let factor = 10.0_f32.powf(3.0 / 20.0);
        let out = rendered(&project);
        for (actual, original) in out.iter().zip(source.iter()) {
            assert_close(*actual, original * factor, 1e-6);
        }
    }

    #[test]
    fn gain_six_db_is_about_double() {
        let mut project = mono(&[0.25]);
        project.push(Edit::Gain {
            range: Range::new(0, 1),
            db: 6.0,
        });
        let out = rendered(&project);
        // 6 dB is 1.99526×; within 1% of doubling.
        assert_close(out[0], 0.5, 0.005);
    }

    #[test]
    fn gain_zero_db_is_identity() {
        let source = [0.1, -0.2, 0.3, -0.4];
        let mut project = mono(&source);
        project.push(Edit::Gain {
            range: Range::new(0, 4),
            db: 0.0,
        });
        assert_eq!(rendered(&project), source);
    }

    #[test]
    fn fade_in_endpoints_and_midpoint() {
        let mut project = mono(&[1.0; 5]);
        project.push(Edit::FadeIn {
            range: Range::new(0, 5),
        });
        let out = rendered(&project);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[4], 1.0);
        assert_close(out[2], 0.5, 1e-6);
        for (index, expected) in [0.0, 0.25, 0.5, 0.75, 1.0].iter().enumerate() {
            assert_close(out[index], *expected, 1e-6);
        }
    }

    #[test]
    fn fade_out_endpoints_and_midpoint() {
        let mut project = mono(&[1.0; 5]);
        project.push(Edit::FadeOut {
            range: Range::new(0, 5),
        });
        let out = rendered(&project);
        assert_eq!(out[0], 1.0);
        assert_eq!(out[4], 0.0);
        assert_close(out[2], 0.5, 1e-6);
        for (index, expected) in [1.0, 0.75, 0.5, 0.25, 0.0].iter().enumerate() {
            assert_close(out[index], *expected, 1e-6);
        }
    }

    #[test]
    fn fade_is_monotonic() {
        let mut fade_in = mono(&[1.0; 8]);
        fade_in.push(Edit::FadeIn {
            range: Range::new(0, 8),
        });
        let out = rendered(&fade_in);
        assert!(out.windows(2).all(|pair| pair[0] <= pair[1]));

        let mut fade_out = mono(&[1.0; 8]);
        fade_out.push(Edit::FadeOut {
            range: Range::new(0, 8),
        });
        let out = rendered(&fade_out);
        assert!(out.windows(2).all(|pair| pair[0] >= pair[1]));
    }

    #[test]
    fn normalize_peak_reaches_target() {
        let mut project = mono(&[0.2, -0.5, 0.1]);
        project.push(Edit::Normalize {
            range: Range::new(0, 3),
            target: 0.8,
        });
        let out = rendered(&project);
        let peak = out
            .iter()
            .fold(0.0_f32, |max, sample| max.max(sample.abs()));
        assert_close(peak, 0.8, 1e-6);
        assert_close(out[0], 0.32, 1e-6);
        assert_close(out[1], -0.8, 1e-6);
        assert_close(out[2], 0.16, 1e-6);
    }

    #[test]
    fn normalize_silence_stays_silent() {
        let mut project = mono(&[0.0, 0.0, 0.0]);
        project.push(Edit::Normalize {
            range: Range::new(0, 3),
            target: 0.8,
        });
        let out = rendered(&project);
        assert!(out.iter().all(|sample| *sample == 0.0));
        assert!(out.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn silence_zeroes_range_only() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        project.push(Edit::Silence {
            range: Range::new(1, 3),
        });
        assert_eq!(rendered(&project), [1.0, 0.0, 0.0, 4.0, 5.0]);
    }

    #[test]
    fn silence_ramps_edges_on_long_selection_to_prevent_clicks() {
        // 48 kHz mono, 0.1 s of a constant 0.8, silenced across 1000..3800.
        let source = vec![0.8_f32; 4_800];
        let mut project = mono(&source);
        project.push(Edit::Silence {
            range: Range::new(1_000, 3_800),
        });
        let out = rendered(&project);
        assert_eq!(out.len(), source.len(), "length is preserved");

        // 5 ms at 48 kHz is 240 frames, so the interior past both ramps is exactly zero.
        assert!(
            out[1_240..3_560].iter().all(|sample| *sample == 0.0),
            "the interior of the silenced range is exactly zero"
        );
        // Outside the selection the take is untouched.
        assert!(out[..1_000].iter().all(|sample| *sample == 0.8));
        assert!(out[3_800..].iter().all(|sample| *sample == 0.8));

        // Both seams ramp over the 5 ms window, so no adjacent pair jumps.
        let max_step = out
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_step < 0.03,
            "both silence edges should be click-free (< 0.03), got {max_step}"
        );
    }

    #[test]
    fn room_tone_fills_selection_with_quiet_ambient_floor() {
        // 1 s at 48 kHz: 0.5 s of quiet room tone, then 0.5 s of a loud 0.5 tone.
        let mut source: Vec<f32> = noise_signal(24_000, 3)
            .into_iter()
            .map(|sample| sample * 0.002)
            .collect();
        source.extend(vec![0.5_f32; 24_000]);
        let mut project = mono(&source);
        project.push(Edit::RoomTone {
            range: Range::new(30_000, 40_000),
        });
        let out = rendered(&project);
        assert_eq!(out.len(), source.len(), "length is preserved");

        // Past the 5 ms crossfades the selection holds quiet room tone, not the loud tone.
        let filled = &out[30_240..39_760];
        assert!(
            filled.iter().all(|sample| sample.abs() < 0.05),
            "the filled range should sit at the quiet ambient floor"
        );
        assert!(
            filled.iter().any(|sample| *sample != 0.0),
            "the filled range must carry room tone, not digital silence"
        );
        // Outside the selection the take is untouched.
        assert_eq!(out[29_999], 0.5);
        assert_eq!(out[40_000], 0.5);
        // The crossfades into the loud neighbours keep both seams click-free.
        let max_step = out[29_990..40_010]
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_step < 0.03,
            "both room-tone edges should be click-free (< 0.03), got {max_step}"
        );
    }

    #[test]
    fn delete_ripples_later_audio() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        project.push(Edit::Delete {
            range: Range::new(1, 3),
        });
        assert_eq!(rendered(&project), [1.0, 4.0, 5.0]);
    }

    #[test]
    fn interior_delete_crossfades_over_5ms_to_prevent_clicks() {
        // 48 kHz mono: first half is +0.8, second half is -0.8 (worst-case 1.6 step).
        let mut source = vec![0.8_f32; 4_800];
        source.extend(vec![-0.8_f32; 4_800]);
        let mut project = mono(&source);
        // Delete 1000..5800 (4800 frames), leaving a seam between +0.8 and -0.8.
        project.push(Edit::Delete {
            range: Range::new(1_000, 5_800),
        });
        let out = rendered(&project);
        assert_eq!(out.len(), 4_800, "exact length is preserved");

        // Without crossfade, samples[999] = +0.8 and samples[1000] = -0.8 (diff = 1.6).
        // With the 5 ms (240-sample) raised-cosine crossfade, every adjacent step is tiny.
        let max_step = out
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_step < 0.03,
            "splice step should be smooth (< 0.03), got {max_step}"
        );
        // Well past the 240-sample crossfade, the post-cut signal is untouched.
        assert_close(out[1_300], -0.8, 1e-6);
    }

    #[test]
    fn interior_delete_keeps_constant_signal_and_silence_flat() {
        let mut constant = mono(&vec![0.5_f32; 4_800]);
        constant.push(Edit::Delete {
            range: Range::new(1_000, 2_000),
        });
        let out = rendered(&constant);
        assert_eq!(out.len(), 3_800);
        assert!(out.iter().all(|&s| (s - 0.5).abs() < 1e-6));

        let mut silence = mono(&vec![0.0_f32; 4_800]);
        silence.push(Edit::Delete {
            range: Range::new(1_000, 2_000),
        });
        assert!(rendered(&silence).iter().all(|&s| s == 0.0));
    }

    #[test]
    fn delete_at_both_ends() {
        let mut front = mono(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        front.push(Edit::Delete {
            range: Range::new(0, 2),
        });
        assert_eq!(rendered(&front), [3.0, 4.0, 5.0]);

        let mut back = mono(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        back.push(Edit::Delete {
            range: Range::new(3, 5),
        });
        assert_eq!(rendered(&back), [1.0, 2.0, 3.0]);
    }

    #[test]
    fn delete_everything_leaves_empty_take() {
        let mut project = mono(&[1.0, 2.0, 3.0]);
        project.push(Edit::Delete {
            range: Range::new(0, 3),
        });
        let out = project.render();
        assert!(out.samples.is_empty());
        assert_eq!(out.sample_rate, 48_000);
        assert_eq!(out.channels, 1);
    }

    #[test]
    fn edit_order_matters() {
        let source = [0.1, -0.2, 0.3];

        // Normalize then gain: the gain lifts the normalized peak above target.
        let mut gain_last = mono(&source);
        gain_last.push(Edit::Normalize {
            range: Range::new(0, 3),
            target: 0.5,
        });
        gain_last.push(Edit::Gain {
            range: Range::new(0, 3),
            db: 6.0,
        });

        // Gain then normalize: the peak is pinned back to the target.
        let mut normalize_last = mono(&source);
        normalize_last.push(Edit::Gain {
            range: Range::new(0, 3),
            db: 6.0,
        });
        normalize_last.push(Edit::Normalize {
            range: Range::new(0, 3),
            target: 0.5,
        });

        let peak = |samples: &[f32]| {
            samples
                .iter()
                .fold(0.0_f32, |max, sample| max.max(sample.abs()))
        };
        let first = peak(&rendered(&gain_last));
        let second = peak(&rendered(&normalize_last));
        assert_close(second, 0.5, 1e-6);
        assert!(
            first > 0.9,
            "gain after normalize should exceed 0.9, got {first}"
        );
        assert!((first - second).abs() > 0.1);
    }

    #[test]
    fn undo_restores_previous_render() {
        let mut project = mono(&[0.1, 0.2, 0.3]);
        let initial = rendered(&project);

        project.push(Edit::Gain {
            range: Range::new(0, 3),
            db: 6.0,
        });
        let after_gain = rendered(&project);
        project.push(Edit::Silence {
            range: Range::new(0, 1),
        });

        assert!(project.undo());
        assert_eq!(rendered(&project), after_gain);
        assert!(project.undo());
        assert_eq!(rendered(&project), initial);
        assert!(!project.can_undo());
        // The later state is still reachable.
        assert!(project.can_redo());
    }

    #[test]
    fn redo_restores_next_render() {
        let mut project = mono(&[0.1, 0.2, 0.3]);
        project.push(Edit::Gain {
            range: Range::new(0, 3),
            db: 6.0,
        });
        let after_gain = rendered(&project);
        project.push(Edit::Silence {
            range: Range::new(0, 1),
        });
        let after_silence = rendered(&project);

        assert!(project.undo());
        assert!(project.undo());
        assert_eq!(rendered(&project), [0.1, 0.2, 0.3]);

        assert!(project.redo());
        assert_eq!(rendered(&project), after_gain);
        assert!(project.redo());
        assert_eq!(rendered(&project), after_silence);
        assert!(!project.can_redo());
        assert!(!project.redo());
    }

    #[test]
    fn new_edit_clears_redo() {
        let mut project = mono(&[0.1, 0.2, 0.3]);
        project.push(Edit::Gain {
            range: Range::new(0, 3),
            db: 6.0,
        });
        project.undo();
        assert!(project.can_redo());

        project.push(Edit::Silence {
            range: Range::new(0, 1),
        });
        assert!(!project.can_redo());
        assert!(!project.redo());
    }

    #[test]
    fn undo_with_empty_history_is_noop() {
        let mut project = mono(&[0.1, 0.2, 0.3]);
        let initial = rendered(&project);
        assert!(!project.can_undo());
        assert!(!project.undo());
        assert_eq!(rendered(&project), initial);
    }

    #[test]
    fn ranges_clamp_to_take() {
        let mut silence = mono(&[1.0, 2.0, 3.0, 4.0]);
        silence.push(Edit::Silence {
            range: Range::new(2, 100),
        });
        assert_eq!(rendered(&silence), [1.0, 2.0, 0.0, 0.0]);

        let mut delete = mono(&[1.0, 2.0, 3.0, 4.0]);
        delete.push(Edit::Delete {
            range: Range::new(2, 100),
        });
        assert_eq!(rendered(&delete), [1.0, 2.0]);
    }

    #[test]
    fn inverted_and_empty_ranges_are_noops() {
        let source = [1.0, 2.0, 3.0, 4.0];

        let mut inverted = mono(&source);
        inverted.push(Edit::Silence {
            range: Range::new(3, 1),
        });
        assert_eq!(rendered(&inverted), source);

        let mut empty = mono(&source);
        empty.push(Edit::Delete {
            range: Range::new(2, 2),
        });
        assert_eq!(rendered(&empty), source);
    }

    #[test]
    fn empty_source_never_panics() {
        let mut project = Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: Vec::new(),
        });
        project.push(Edit::Gain {
            range: Range::new(0, 10),
            db: 6.0,
        });
        project.push(Edit::FadeIn {
            range: Range::new(0, 10),
        });
        project.push(Edit::Normalize {
            range: Range::new(0, 10),
            target: 0.5,
        });
        project.push(Edit::Silence {
            range: Range::new(0, 10),
        });
        project.push(Edit::Delete {
            range: Range::new(0, 10),
        });

        let out = project.render();
        assert!(out.samples.is_empty());
        assert_eq!(out.sample_rate, 48_000);
        assert_eq!(out.channels, 1);
    }

    #[test]
    fn stereo_channels_are_processed_per_frame() {
        let source = Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: vec![0.1, -0.1, 0.2, -0.2, 0.3, -0.3],
        };
        let mut project = Project::new(source);
        project.push(Edit::Delete {
            range: Range::new(1, 2),
        });
        project.push(Edit::Gain {
            range: Range::new(0, 2),
            db: 6.0,
        });

        let out = rendered(&project);
        assert_eq!(out.len(), 4);
        let factor = 10.0_f32.powf(6.0 / 20.0);
        assert_close(out[0], 0.1 * factor, 1e-6);
        assert_close(out[1], -0.1 * factor, 1e-6);
        assert_close(out[2], 0.3 * factor, 1e-6);
        assert_close(out[3], -0.3 * factor, 1e-6);
    }

    #[test]
    fn undo_history_is_capped_at_one_hundred_states() {
        let mut project = mono(&[1.0, 1.0]);
        for step in 0..150 {
            project.push(Edit::Gain {
                range: Range::new(0, 1),
                db: step as f32 * 0.1,
            });
        }

        let mut steps = 0;
        while project.undo() {
            steps += 1;
        }
        assert_eq!(
            steps, UNDO_LIMIT,
            "history keeps exactly the last 100 states"
        );
    }

    #[test]
    fn push_group_undoes_all_edits_as_one_step() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0]);
        let initial = rendered(&project);

        project.push_group(&[
            Edit::Silence {
                range: Range::new(0, 1),
            },
            Edit::Delete {
                range: Range::new(2, 3),
            },
        ]);
        assert_eq!(rendered(&project), [0.0, 2.0, 4.0]);

        assert!(project.undo());
        assert_eq!(
            rendered(&project),
            initial,
            "one undo restores the whole group"
        );
        assert!(!project.can_undo(), "the group counted as one state");
        assert!(project.can_redo());
    }

    #[test]
    fn push_group_redo_restores_the_whole_group() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0]);
        project.push_group(&[
            Edit::Silence {
                range: Range::new(0, 1),
            },
            Edit::Delete {
                range: Range::new(2, 3),
            },
        ]);
        let after = rendered(&project);

        assert!(project.undo());
        assert!(project.redo());
        assert_eq!(rendered(&project), after, "redo restores the whole group");
        assert!(!project.can_redo());
    }

    #[test]
    fn push_group_respects_the_one_hundred_state_cap() {
        let mut project = mono(&[1.0, 1.0]);
        for step in 0..150 {
            project.push_group(&[
                Edit::Gain {
                    range: Range::new(0, 1),
                    db: step as f32 * 0.1,
                },
                Edit::Gain {
                    range: Range::new(1, 2),
                    db: step as f32 * 0.1,
                },
            ]);
        }

        let mut steps = 0;
        while project.undo() {
            steps += 1;
        }
        assert_eq!(steps, UNDO_LIMIT, "the cap counts snapshots, one per group");
        assert_eq!(
            project.edits().len(),
            (150 - UNDO_LIMIT) * 2,
            "each unreachable group still holds both of its edits"
        );
    }

    #[test]
    fn an_empty_push_group_is_a_noop() {
        let mut project = mono(&[1.0, 2.0]);
        project.push_group(&[]);
        assert!(!project.can_undo());
        assert!(!project.can_redo());
        assert_eq!(rendered(&project), [1.0, 2.0]);
    }

    #[test]
    fn one_frame_fades_hit_their_documented_ends() {
        let mut fade_in = mono(&[1.0]);
        fade_in.push(Edit::FadeIn {
            range: Range::new(0, 1),
        });
        assert_eq!(rendered(&fade_in), [1.0], "a one-frame fade-in keeps gain");

        let mut fade_out = mono(&[1.0]);
        fade_out.push(Edit::FadeOut {
            range: Range::new(0, 1),
        });
        assert_eq!(rendered(&fade_out), [0.0], "a one-frame fade-out silences");
    }

    // --- Cleanup (CLN-03..CLN-11, D-05) ---

    use aura_dsp::DeEssSettings;

    /// Deterministic pseudo-noise so cleanup changes the audio measurably.
    fn noise_signal(len: usize, seed: u32) -> Vec<f32> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    fn cleanup_a() -> CleanupSettings {
        CleanupSettings {
            noise_removal: Some(-18.0),
            ..CleanupSettings::default()
        }
    }

    fn cleanup_b() -> CleanupSettings {
        CleanupSettings {
            noise_removal: Some(-12.0),
            de_ess: Some(DeEssSettings::default()),
            ..CleanupSettings::default()
        }
    }

    fn cleanup_count(project: &Project) -> usize {
        project
            .edits()
            .iter()
            .filter(|edit| matches!(edit, Edit::Cleanup { .. }))
            .count()
    }

    fn cleanup_index(project: &Project) -> usize {
        project
            .edits()
            .iter()
            .position(|edit| matches!(edit, Edit::Cleanup { .. }))
            .expect("the edit list holds a cleanup")
    }

    /// Run the real production cleanup on a one-channel buffer. This calls the
    /// same `cleanup()` the render path uses, so the test cannot drift from it.
    fn production_cleanup(input: &[f32], sample_rate: u32, settings: &CleanupSettings) -> Vec<f32> {
        production_cleanup_with(
            input,
            sample_rate,
            settings,
            aura_ai::registry(),
            &mut Vec::new(),
        )
    }

    /// [`production_cleanup`] over an explicit registry, for the fallback tests.
    fn production_cleanup_with(
        input: &[f32],
        sample_rate: u32,
        settings: &CleanupSettings,
        registry: &aura_ai::ModelRegistry,
        failures: &mut Vec<(&'static str, String)>,
    ) -> Vec<f32> {
        let mut buffer = input.to_vec();
        super::cleanup(&mut buffer, 1, sample_rate, settings, registry, failures);
        buffer
    }

    #[test]
    fn cleanup_replaces_in_place_so_it_never_stacks() {
        let source = noise_signal(4096, 7);
        let len = source.len();
        let mut project = mono(&source);
        // A preceding edit pins the cleanup at a non-zero index.
        project.push(Edit::Gain {
            range: Range::new(0, len),
            db: 0.0,
        });

        project.set_cleanup(cleanup_a());
        let index = cleanup_index(&project);
        assert_eq!(index, 1);
        project.set_cleanup(cleanup_b());

        assert_eq!(cleanup_count(&project), 1, "never a second cleanup edit");
        assert_eq!(cleanup_index(&project), index, "same index in the list");
        assert_eq!(
            project.edits()[index],
            Edit::Cleanup {
                settings: cleanup_b()
            },
            "the edit list stays PartialEq-comparable"
        );
        assert_eq!(
            rendered(&project),
            production_cleanup(&source, 48_000, &cleanup_b()),
            "the render is the last settings applied once"
        );
    }

    #[test]
    fn replacing_cleanup_is_one_undo_step() {
        let source = noise_signal(4096, 11);
        let mut project = mono(&source);

        project.set_cleanup(cleanup_a());
        let first = rendered(&project);
        project.set_cleanup(cleanup_b());
        let second = rendered(&project);
        assert_ne!(first, second, "the two settings must differ for this test");

        assert!(project.undo());
        assert_eq!(
            rendered(&project),
            first,
            "one undo restores the first render"
        );
        assert_eq!(
            project.edits(),
            [Edit::Cleanup {
                settings: cleanup_a()
            }],
            "the first settings come back in one step"
        );
        assert!(project.can_undo(), "the append is the other history state");

        assert!(project.redo());
        assert_eq!(
            rendered(&project),
            second,
            "redo restores the second render"
        );
        assert_eq!(
            project.edits(),
            [Edit::Cleanup {
                settings: cleanup_b()
            }]
        );

        // The append and the replace are exactly two history states, not three.
        assert!(project.undo());
        assert!(project.undo());
        assert!(!project.can_undo(), "a replace is one step, not two");
        assert!(project.edits().is_empty());
    }

    #[test]
    fn cleanup_passes_stack_in_order() {
        let source = noise_signal(8_000, 7);
        let mut project = mono(&source);
        project.push(Edit::Cleanup {
            settings: cleanup_a(),
        });
        project.push(Edit::Cleanup {
            settings: cleanup_b(),
        });

        assert_eq!(cleanup_count(&project), 2, "both passes are in the list");
        let first = production_cleanup(&source, 48_000, &cleanup_a());
        let expected = production_cleanup(&first, 48_000, &cleanup_b());
        assert_eq!(
            rendered(&project),
            expected,
            "pass 2 processes pass 1's output"
        );
    }

    #[test]
    fn remove_last_cleanup_keeps_earlier_passes_and_undo_restores_it() {
        let mut project = mono(&[0.5; 4_000]);
        project.push(Edit::Cleanup {
            settings: cleanup_a(),
        });
        project.push(Edit::Cleanup {
            settings: cleanup_b(),
        });

        assert!(project.remove_last_cleanup());
        assert_eq!(cleanup_count(&project), 1, "only the last pass goes");
        assert_eq!(
            project.edits(),
            [Edit::Cleanup {
                settings: cleanup_a()
            }],
            "the first pass stays in order"
        );

        assert!(project.undo());
        assert_eq!(cleanup_count(&project), 2, "undo restores the last pass");

        assert!(project.remove_last_cleanup());
        assert!(project.remove_last_cleanup());
        assert_eq!(cleanup_count(&project), 0, "both passes can be removed");
        assert!(
            !project.remove_last_cleanup(),
            "removing when no pass exists is a no-op"
        );
    }

    #[test]
    fn cleanup_wav_matches_the_edit_lists_last_pass() {
        let source = noise_signal(8_000, 17);
        let mut project = mono(&source);
        project.push(Edit::Cleanup {
            settings: cleanup_a(),
        });
        let before = project.render();
        let expected = production_cleanup(&before.samples, 48_000, &cleanup_b());

        let pass = cleanup_wav(&before, cleanup_b());

        assert_eq!(pass.wav.samples, expected);
        assert_eq!(pass.wav.sample_rate, before.sample_rate);
        assert_eq!(pass.wav.channels, before.channels);
    }

    #[test]
    fn empty_settings_remove_the_cleanup_and_undo_restores_it() {
        let source = noise_signal(4096, 13);
        let mut project = mono(&source);

        project.set_cleanup(cleanup_a());
        let cleaned = rendered(&project);
        assert_eq!(cleanup_count(&project), 1);

        project.set_cleanup(CleanupSettings::default());
        assert_eq!(cleanup_count(&project), 0, "all-off removes the operation");
        assert!(project.edits().is_empty());
        assert_eq!(
            rendered(&project),
            source,
            "removing cleanup restores the source"
        );

        assert!(project.undo());
        assert_eq!(cleanup_count(&project), 1, "undo brings the cleanup back");
        assert_eq!(rendered(&project), cleaned);

        assert!(project.redo());
        assert_eq!(cleanup_count(&project), 0);
    }

    #[test]
    fn empty_settings_without_a_cleanup_are_a_noop() {
        let mut project = mono(&noise_signal(64, 17));
        project.set_cleanup(CleanupSettings::default());
        assert!(project.edits().is_empty());
        assert!(!project.can_undo(), "nothing changed, so no history");
    }

    #[test]
    fn reapplying_identical_settings_records_no_history() {
        let mut project = mono(&noise_signal(2048, 19));
        project.set_cleanup(cleanup_a());
        project.set_cleanup(cleanup_a());
        assert_eq!(project.edits().len(), 1);

        assert!(project.undo());
        assert!(!project.can_undo(), "the identical call added no step");
        assert!(project.edits().is_empty());
    }

    #[test]
    fn cleanup_keeps_its_position_between_other_edits() {
        let source = noise_signal(4096, 23);
        let len = source.len();
        let before_db = 3.0;
        let after_db = -6.0;

        let mut project = mono(&source);
        project.push(Edit::Gain {
            range: Range::new(0, len),
            db: before_db,
        });
        project.set_cleanup(cleanup_a());
        project.push(Edit::Gain {
            range: Range::new(0, len),
            db: after_db,
        });
        assert_eq!(cleanup_index(&project), 1, "cleanup sits in the middle");

        // Replacing must not move it.
        project.set_cleanup(cleanup_b());
        assert_eq!(cleanup_index(&project), 1, "replace keeps the position");
        assert_eq!(project.edits().len(), 3);

        let mut expected: Vec<f32> = source
            .iter()
            .map(|sample| sample * 10.0_f32.powf(before_db / 20.0))
            .collect();
        expected = production_cleanup(&expected, 48_000, &cleanup_b());
        for sample in &mut expected {
            *sample *= 10.0_f32.powf(after_db / 20.0);
        }
        assert_eq!(
            rendered(&project),
            expected,
            "the render is the in-order result"
        );
    }

    #[test]
    fn cleanup_processes_stereo_channels_independently() {
        let left = noise_signal(4096, 29);
        let right: Vec<f32> = noise_signal(4096, 31)
            .iter()
            .map(|sample| sample * 0.25 + 0.1)
            .collect();
        let mut interleaved = Vec::with_capacity(left.len() * 2);
        for (l, r) in left.iter().zip(right.iter()) {
            interleaved.push(*l);
            interleaved.push(*r);
        }

        let mut project = Project::new(Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: interleaved,
        });
        project.set_cleanup(cleanup_b());
        let out = rendered(&project);

        assert_eq!(out.len(), left.len() * 2);
        let left_out: Vec<f32> = out.iter().step_by(2).copied().collect();
        let right_out: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
        assert_eq!(
            left_out,
            production_cleanup(&left, 48_000, &cleanup_b()),
            "left channel equals the mono result"
        );
        assert_eq!(
            right_out,
            production_cleanup(&right, 48_000, &cleanup_b()),
            "right channel equals the mono result"
        );
        assert_ne!(
            left_out, right_out,
            "the channels carried different content"
        );
    }

    #[test]
    fn a_failed_backend_is_reported_once_and_the_take_still_renders() {
        /// An external backend that is installed but fails every run.
        struct BrokenBackend;

        impl aura_ai::DenoiseBackend for BrokenBackend {
            fn info(&self) -> aura_ai::ModelInfo {
                aura_ai::ModelInfo {
                    name: "Broken test backend",
                    version: "test",
                    size_bytes: 0,
                    sample_rate: 48_000,
                }
            }

            fn denoise(
                &self,
                _input: &[f32],
                _sample_rate: u32,
                _reduction_db: f32,
            ) -> Result<Vec<f32>, aura_ai::DenoiseError> {
                Err(aura_ai::DenoiseError::Process {
                    code: Some(9),
                    stderr: "boom".into(),
                })
            }
        }

        let left = noise_signal(4096, 43);
        let right = noise_signal(4096, 47);
        let mut interleaved = Vec::with_capacity(left.len() * 2);
        for (l, r) in left.iter().zip(right.iter()) {
            interleaved.push(*l);
            interleaved.push(*r);
        }
        let mut project = Project::new(Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: interleaved,
        });
        project.set_cleanup(cleanup_b());

        let registry = aura_ai::registry_with_backend(BrokenBackend);
        let report = project.render_with(&registry);

        assert_eq!(
            report.failures.len(),
            1,
            "a stereo take reports the failing backend once, not once per channel"
        );
        assert_eq!(report.failures[0].0, "Broken test backend");
        assert!(
            report.failures[0].1.contains("boom"),
            "the backend's real message is kept, got {}",
            report.failures[0].1
        );

        // The fallback is exactly the embedded model, channel by channel.
        let embedded = aura_ai::registry_from(aura_ai::config::BackendSelection::Embedded);
        let mut fallback_failures = Vec::new();
        let left_expected = production_cleanup_with(
            &left,
            48_000,
            &cleanup_b(),
            &embedded,
            &mut fallback_failures,
        );
        assert!(
            fallback_failures.is_empty(),
            "the embedded model never fails"
        );
        let left_out: Vec<f32> = report.wav.samples.iter().step_by(2).copied().collect();
        assert_eq!(
            left_out, left_expected,
            "the failing external backend left the embedded model's audio in place"
        );
    }

    #[test]
    fn cleanup_preserves_length_and_silence() {
        let mut silent = mono(&[0.0; 4096]);
        silent.set_cleanup(cleanup_b());
        let out = rendered(&silent);
        assert_eq!(out.len(), 4096, "length is preserved");
        assert!(
            out.iter().all(|sample| *sample == 0.0),
            "pure silence stays silent"
        );
        assert!(out.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn cleanup_on_an_empty_take_does_not_panic() {
        let mut project = Project::new(Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: Vec::new(),
        });
        project.set_cleanup(cleanup_b());
        assert_eq!(cleanup_count(&project), 1);

        let out = project.render();
        assert!(out.samples.is_empty());
        assert_eq!(out.channels, 2);
        assert_eq!(out.sample_rate, 48_000);
    }

    #[test]
    fn cleanup_render_runs_the_model_and_changes_the_take() {
        // 1 s of deterministic noise, cleaned at the strongest amount.
        let source = noise_signal(48_000, 41);
        let len = source.len();
        let mut project = mono(&source);
        project.set_cleanup(CleanupSettings {
            noise_removal: Some(-30.0),
            ..CleanupSettings::default()
        });

        let out = rendered(&project);
        assert_eq!(out.len(), len, "the model pass preserves length");
        assert!(
            out.iter().all(|sample| sample.is_finite()),
            "the model pass leaves finite audio"
        );
        assert_ne!(out, source, "the embedded model changes the noise take");
    }

    #[test]
    fn markers_sort_rename_remove_and_undo() {
        let mut project = mono(&[0.0; 1000]);
        let i_late = project.add_marker(800, "Outro");
        assert_eq!(i_late, Some(0));
        let i_early = project.add_marker(200, "  ");
        assert_eq!(i_early, Some(0));
        assert_eq!(project.markers().len(), 2);
        assert_eq!(project.markers()[0].frame, 200);
        // "Outro" is custom, so the first default is still Marker 1.
        assert_eq!(project.markers()[0].label, "Marker 1");
        assert_eq!(project.markers()[1].frame, 800);
        assert_eq!(project.markers()[1].label, "Outro");

        assert!(project.rename_marker(0, "  Intro  "));
        assert_eq!(project.markers()[0].label, "Intro");
        assert!(
            !project.rename_marker(0, "Intro"),
            "no-op rename returns false"
        );

        assert!(project.remove_marker(1));
        assert_eq!(project.markers().len(), 1);

        // Undo remove -> restores Outro; undo rename -> restores Marker 1; redo re-applies Intro.
        assert!(project.undo());
        assert_eq!(project.markers().len(), 2);
        assert_eq!(project.markers()[1].label, "Outro");
        assert!(project.undo());
        assert_eq!(project.markers()[0].label, "Marker 1");
        assert!(project.redo());
        assert_eq!(project.markers()[0].label, "Intro");
    }

    #[test]
    fn removing_several_markers_is_one_undo_step() {
        let mut project = mono(&[0.0; 1000]);
        for frame in [100, 300, 500, 700] {
            project.add_marker(frame, "");
        }
        assert_eq!(project.remove_markers(&[1, 3, 3, 9]), 2);
        let frames: Vec<usize> = project.markers().iter().map(|m| m.frame).collect();
        assert_eq!(frames, [100, 500]);
        assert_eq!(project.remove_markers(&[7]), 0, "nothing to remove");
        assert!(project.undo());
        assert_eq!(project.markers().len(), 4, "one undo restores both");
    }

    #[test]
    fn inserting_an_earlier_marker_never_relabels_existing_ones() {
        let mut project = mono(&[0.0; 1000]);
        project.add_marker(800, "");
        project.add_marker(200, "");
        project.add_marker(500, "");
        let pins: Vec<(usize, &str)> = project
            .markers()
            .iter()
            .map(|marker| (marker.frame, marker.label.as_str()))
            .collect();
        assert_eq!(
            pins,
            vec![(200, "Marker 2"), (500, "Marker 3"), (800, "Marker 1")],
            "each marker keeps its label and the new pin takes the next unused number"
        );
    }

    #[test]
    fn removing_a_marker_keeps_remaining_labels_and_never_reuses_a_number_in_use() {
        let mut project = mono(&[0.0; 1000]);
        project.add_marker(200, "");
        project.add_marker(500, "");
        project.add_marker(800, "");
        assert!(project.remove_marker(1));
        let pins: Vec<(usize, &str)> = project
            .markers()
            .iter()
            .map(|marker| (marker.frame, marker.label.as_str()))
            .collect();
        assert_eq!(pins, vec![(200, "Marker 1"), (800, "Marker 3")]);
        project.add_marker(600, "");
        assert_eq!(project.markers()[1].label, "Marker 4");
    }

    #[test]
    fn a_second_marker_at_the_same_frame_is_refused() {
        let mut project = mono(&[0.0; 1000]);
        assert_eq!(project.add_marker(300, ""), Some(0));
        assert_eq!(project.add_marker(300, "Again"), None);
        assert_eq!(project.markers().len(), 1);
        // Frames past the end clamp, so two of them collide too.
        assert_eq!(project.add_marker(5_000, ""), Some(1));
        assert_eq!(project.add_marker(9_000, ""), None);
        assert_eq!(project.markers().len(), 2);
        // The refused add recorded no undo step: one undo removes only the last real marker.
        assert!(project.undo());
        assert_eq!(project.markers().len(), 1);
    }

    #[test]
    fn ripple_delete_keeps_labels_and_merges_markers_that_collide() {
        let mut project = mono(&[0.0; 1000]);
        project.add_marker(100, "");
        project.add_marker(500, "");
        project.add_marker(900, "");
        // Delete [400, 600): drops the 500 marker, shifts the 900 marker to 700.
        project.push(Edit::Delete {
            range: Range::new(400, 600),
        });
        let pins: Vec<(usize, &str)> = project
            .markers()
            .iter()
            .map(|marker| (marker.frame, marker.label.as_str()))
            .collect();
        assert_eq!(pins, vec![(100, "Marker 1"), (700, "Marker 3")]);

        // Markers on both edges of a cut land on one frame and collapse into one.
        let mut project = mono(&[0.0; 1000]);
        project.add_marker(400, "");
        project.add_marker(600, "");
        project.push(Edit::Delete {
            range: Range::new(400, 600),
        });
        assert_eq!(project.markers().len(), 1);
        assert_eq!(project.markers()[0].frame, 400);
    }

    #[test]
    fn ripple_delete_remaps_markers_and_undo_restores_them() {
        let mut project = mono(&[0.0; 1000]).with_markers(vec![
            Marker {
                frame: 100,
                label: "Before".into(),
            },
            Marker {
                frame: 200,
                label: "AtStart".into(),
            },
            Marker {
                frame: 300,
                label: "Inside".into(),
            },
            Marker {
                frame: 400,
                label: "AtEnd".into(),
            },
            Marker {
                frame: 700,
                label: "After".into(),
            },
        ]);

        // Delete [200, 400): removes 200 frames, drops "Inside", shifts "After" left by 200.
        // "AtEnd" would land on "AtStart"'s frame, so the two merge into the earlier one.
        project.push(Edit::Delete {
            range: Range::new(200, 400),
        });
        let frames_and_labels: Vec<(usize, &str)> = project
            .markers()
            .iter()
            .map(|m| (m.frame, m.label.as_str()))
            .collect();
        assert_eq!(
            frames_and_labels,
            vec![(100, "Before"), (200, "AtStart"), (500, "After")]
        );

        // Undo restores all 5 original marker frames.
        assert!(project.undo());
        let restored: Vec<(usize, &str)> = project
            .markers()
            .iter()
            .map(|m| (m.frame, m.label.as_str()))
            .collect();
        assert_eq!(
            restored,
            vec![
                (100, "Before"),
                (200, "AtStart"),
                (300, "Inside"),
                (400, "AtEnd"),
                (700, "After"),
            ]
        );
    }

    #[test]
    fn push_group_reverse_deletes_remap_markers_correctly() {
        // Mirrors Truncate Silence: deletes are pushed in reverse order as one undo group.
        let mut project = mono(&[0.0; 1000]).with_markers(vec![
            Marker {
                frame: 50,
                label: "A".into(),
            },
            Marker {
                frame: 400,
                label: "B".into(),
            },
            Marker {
                frame: 850,
                label: "C".into(),
            },
        ]);
        project.push_group(&[
            Edit::Delete {
                range: Range::new(600, 800), // removes 200 frames before C (850 -> 650)
            },
            Edit::Delete {
                range: Range::new(100, 300), // removes 200 frames before B (400 -> 200) and C (650 -> 450)
            },
        ]);
        let mapped: Vec<(usize, &str)> = project
            .markers()
            .iter()
            .map(|m| (m.frame, m.label.as_str()))
            .collect();
        assert_eq!(mapped, vec![(50, "A"), (200, "B"), (450, "C")]);
        assert!(project.undo());
        assert_eq!(project.markers()[2].frame, 850);
    }
}

//! The Edit screen: one saved take, a selection and zoom, the transport, and the edit actions
//! of EDT-12/13/14/19/26/28.
//!
//! The source WAV is never rewritten. Every action pushes an [`aura_doc::Edit`] on the project's
//! ordered edit list, refreshes the waveform from the re-rendered audio, syncs playback and
//! leaves one undo step. Trim and ripple delete remove time; silence keeps it; fade, normalize
//! and clip gain scale the selection or the whole take.
//!
//! Playback does not open an output device. [`Player`] renders the project and the poll loop
//! pulls realtime-sized blocks from the cached render, so the playhead reads exactly the frames
//! the transport has advanced and a headless snapshot renders the same screen as a window.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aura_audio::{Output, Player};
use aura_doc::{Edit, Project, Range};
use aura_io::{Wav, read_wav};
use aura_wave::{Peaks, Timeline};
use rune::color::Color;
use rune::{
    Align, Cursor, Cx, El, Key, KeyEvent, Phase, Shape, Side, Tx, canvas, col, el, memo, row, text,
};

use crate::components::{
    ChipTone, button_icon, button_secondary, button_with_icon, chip, popover, title_bar,
    toast_action,
};
use crate::theme::{MOTION, Theme, radius, space};
use crate::timecode::{format_khz, format_timecode, seconds_to_tenths};

/// The toolbar row under the title bar (the design's docked toolbar).
const TOOLBAR_HEIGHT: f32 = 44.0;
/// The ruler strip above the waveform.
const RULER_HEIGHT: f32 = 28.0;
/// The transport bar pinned to the bottom.
const TRANSPORT_HEIGHT: f32 = 72.0;
/// Vertical breathing room around the zero line, in points.
const WAVE_PAD: f32 = 8.0;
/// Closest two ruler labels may sit before the step doubles, in points.
const MIN_TICK_SPACING: f32 = 64.0;
/// Width used for the first frame, before the waveform has a laid-out size.
const FALLBACK_WIDTH: f32 = 1232.0;
/// Height used for the first frame, before the waveform has a laid-out size.
const FALLBACK_HEIGHT: f32 = 400.0;
/// The playhead follows the transport at about 60 Hz.
const POLL_INTERVAL: Duration = Duration::from_millis(16);
/// A press that travels less than this many points is a click, not a selection (EDT-03).
const CLICK_SLOP: f32 = 3.0;
/// The zoom ladder from EDT-25, in percent.
const ZOOM_STEPS: [f64; 6] = [25.0, 50.0, 100.0, 200.0, 400.0, 800.0];
/// The narrowest zoom the editor allows (EDT-09, EDT-25).
const MIN_ZOOM: f64 = 25.0;
/// The widest zoom the editor allows (EDT-09, EDT-25).
const MAX_ZOOM: f64 = 800.0;
/// A selection is at least this long so it is always usable (EDT-11).
const MIN_SELECTION_MS: f64 = 10.0;
/// How long an edit toast stays up (GLB-02, EDT-12).
const TOAST_SECS: f64 = 6.0;
/// Clip gain's floor, in dB (EDT-19).
pub const GAIN_MIN_DB: f32 = -24.0;
/// Clip gain's ceiling, in dB (EDT-19).
pub const GAIN_MAX_DB: f32 = 12.0;
/// Clip gain's wheel and keyboard nudge, in dB (EDT-19).
pub const GAIN_STEP_DB: f32 = 0.5;
/// Normalize's default peak target, −1.0 dBFS (EDT-14).
const NORMALIZE_TARGET_DB: f32 = -1.0;

/// Where playback comes from: a silent local player (headless, or before the device opens) or
/// the real output device.
enum Playback {
    /// Transport only; no device. Poll pulls and discards blocks, for headless runs.
    Silent(Player),
    /// A live output stream that owns the shared player and advances the transport itself.
    Device(Box<Output>),
    /// Transient state while the device opens; never observed by a frame.
    Unavailable,
}

/// The loaded half of an Edit screen: the peaks to draw, the take and its playback.
struct Loaded {
    peaks: Peaks,
    /// Kept so a failed device open can rebuild the transport at the same position.
    project: Project,
    playback: Playback,
    /// The real device error from the last open attempt, shown inline.
    device_error: Option<String>,
}

/// State for the Edit screen.
pub struct State {
    /// The saved WAV this screen shows.
    path: PathBuf,
    /// Its file name, shown in the toolbar.
    name: String,
    sample_rate: u32,
    channels: u16,
    duration_secs: f64,
    /// The take, or the real message when it could not be opened.
    loaded: Result<Loaded, String>,
    /// Headless runs never open an output device; the transport advances silently instead.
    silent: bool,
    /// Frame clock of the last poll, so a silent pull covers exactly the elapsed time.
    last_poll: Option<f64>,
    /// Reused silent-playback block; the samples are discarded because no device is open.
    scratch: Vec<f32>,
    /// The visible time window drawn across the lane; starts as the whole take.
    view: View,
    /// The current zoom, as a percentage where 100% is the whole take.
    zoom_percent: f64,
    /// The selected range, in frames, or `None` when nothing is selected (EDT-02, EDT-10).
    selection: Option<Selection>,
    /// The frame the current selection drag started on, so a right-to-left drag works.
    drag_anchor: Option<usize>,
    /// The furthest the pointer has travelled from the press, so a long drag that returns near
    /// its start is still a drag, not a click.
    drag_max_travel: f32,
    /// Whether the zoom popover is open (EDT-25).
    zoom_menu: bool,
    /// Set by `R`: the shell leaves Edit for a fresh Record screen (EDT-23).
    leave: bool,
    /// Bumped after every audio change so the waveform and ruler memos rebuild.
    take_version: u64,
    /// The clip-gain slider value in dB (EDT-19). The displayed value is the gain baked into
    /// the current target range (selection, or the whole take without one).
    gain_db: f32,
    /// The slider value when a gain drag started, so a cancelled drag restores it.
    gain_drag_start: f32,
    /// The bottom-left toast, replaced by each new one and cleared after six seconds.
    toast: Option<Toast>,
}

/// The bottom-left notice after an edit (GLB-02, EDT-12).
struct Toast {
    message: String,
    /// When it disappears, or `f64::INFINITY` for a snapshot scene that must stay visible.
    until: f64,
}

/// What the UI does to selection, zoom and playhead after a committed edit. None of these is
/// undoable (MOD-05, EDT-28).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AfterEdit {
    clear_selection: bool,
    refit: bool,
    playhead_zero: bool,
}

const KEEP_VIEW: AfterEdit = AfterEdit {
    clear_selection: false,
    refit: false,
    playhead_zero: false,
};

const CLEAR_SELECTION: AfterEdit = AfterEdit {
    clear_selection: true,
    refit: false,
    playhead_zero: false,
};

const TRIM_VIEW: AfterEdit = AfterEdit {
    clear_selection: true,
    refit: true,
    playhead_zero: true,
};

impl State {
    /// Open `path` as the Edit screen. A load failure is kept as an inline message.
    ///
    /// `silent` keeps playback device-free (headless runs); a window passes `false` and opens
    /// [`Output`] lazily on the first Play.
    pub fn open(path: &Path, silent: bool) -> Self {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let mut state = Self {
            path: path.to_path_buf(),
            name,
            sample_rate: 0,
            channels: 0,
            duration_secs: 0.0,
            loaded: Err(String::new()),
            silent,
            last_poll: None,
            scratch: Vec::new(),
            view: View::full(0.0),
            zoom_percent: 100.0,
            selection: None,
            drag_anchor: None,
            drag_max_travel: 0.0,
            zoom_menu: false,
            leave: false,
            take_version: 0,
            gain_db: 0.0,
            gain_drag_start: 0.0,
            toast: None,
        };

        match read_wav(path) {
            Ok(wav) => {
                // Build the peaks from the loaded samples before the Wav moves into the
                // project, so no sample buffer is cloned.
                let peaks = Peaks::build(mono_samples(&wav).as_ref(), wav.sample_rate);
                state.sample_rate = wav.sample_rate;
                state.channels = wav.channels;
                state.duration_secs = wav.duration_secs();
                state.view = View::full(state.duration_secs);
                let project = Project::new(wav);
                let player = Player::new(&project);
                state.loaded = Ok(Loaded {
                    peaks,
                    project,
                    playback: Playback::Silent(player),
                    device_error: None,
                });
            }
            Err(error) => state.loaded = Err(error.to_string()),
        }
        state
    }

    /// The take's file name.
    pub fn file_name(&self) -> &str {
        &self.name
    }

    /// The take's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `MONO · 48 kHz` from the real take, or a plain mode before it loads.
    fn monitor_label(&self) -> String {
        let mode = if self.channels <= 1 { "MONO" } else { "STEREO" };
        if self.sample_rate == 0 {
            mode.to_owned()
        } else {
            format!("{mode} · {}", format_khz(self.sample_rate))
        }
    }

    fn peaks(&self) -> Option<&Peaks> {
        self.loaded.as_ref().ok().map(|loaded| &loaded.peaks)
    }

    /// The take length in frames, or `0` before a take loads.
    fn take_frames(&self) -> usize {
        self.peaks().map_or(0, Peaks::frames)
    }

    /// The selection readout shown in the toolbar (EDT-10), or `None` when nothing is selected.
    fn selection_readout(&self) -> Option<String> {
        let selection = self.selection?;
        if selection.is_empty() || self.sample_rate == 0 {
            return None;
        }
        let start = selection.start as f64 / f64::from(self.sample_rate);
        let end = selection.end as f64 / f64::from(self.sample_rate);
        Some(format_selection_readout(start, end, self.zoom_percent))
    }

    /// The visible time window, clamped to the take.
    fn current_view(&self) -> View {
        clamp_view(self.view, self.duration_secs)
    }

    /// Zoom to `percent`, keeping the selection centre (or the playhead) under the same x.
    fn zoom_to(&mut self, percent: f64) {
        let anchor = self.selection.map_or_else(
            || self.position_secs(),
            |selection| selection.center_secs(self.sample_rate),
        );
        let fraction = self.current_view().fraction(anchor);
        self.zoom_percent = percent.clamp(MIN_ZOOM, MAX_ZOOM);
        self.view = zoom_view(self.duration_secs, self.zoom_percent, anchor, fraction);
    }

    /// Step one rung down or up the EDT-25 ladder.
    fn zoom_step(&mut self, up: bool) {
        let target = if up {
            next_zoom_step(self.zoom_percent)
        } else {
            previous_zoom_step(self.zoom_percent)
        };
        self.zoom_to(target);
    }

    /// `0` or `Fit`: the whole take at 100%.
    fn zoom_fit(&mut self) {
        self.zoom_percent = 100.0;
        self.view = View::full(self.duration_secs);
    }

    /// `Shift+Z` or the popover: frame the selection (capped at the 800% zoom limit).
    fn zoom_to_selection(&mut self) {
        let Some(selection) = self.selection else {
            return;
        };
        if selection.is_empty() || self.sample_rate == 0 {
            return;
        }
        let start = selection.start as f64 / f64::from(self.sample_rate);
        let end = selection.end as f64 / f64::from(self.sample_rate);
        let center = (start + end) * 0.5;
        self.zoom_percent = zoom_percent_for_view(
            self.duration_secs,
            View {
                start_secs: start,
                end_secs: end,
            },
        );
        self.view = zoom_view(self.duration_secs, self.zoom_percent, center, 0.5);
    }

    /// Seek the playhead, keeping the play state (EDT-02, EDT-07).
    fn seek_frames(&mut self, frame: usize) {
        let frame = frame.min(self.take_frames());
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        let secs = frame as f64 / f64::from(self.sample_rate);
        match &mut loaded.playback {
            Playback::Device(output) => output.seek_secs(secs),
            Playback::Silent(player) => player.transport_mut().seek_frames(frame),
            Playback::Unavailable => {}
        }
        self.last_poll = None;
    }

    /// Start a drag selection at `frame`.
    fn begin_selection(&mut self, frame: usize) {
        let frame = frame.min(self.take_frames());
        self.drag_anchor = Some(frame);
        self.drag_max_travel = 0.0;
        self.selection = None;
        self.sync_gain_readout();
    }

    /// Record pointer travel so a drag that comes back near its start still counts as a drag.
    fn note_drag_travel(&mut self, travel: f32) {
        if travel.is_finite() {
            self.drag_max_travel = self.drag_max_travel.max(travel);
        }
    }

    /// Extend the drag selection to `frame`, normalized so either drag direction works.
    fn drag_selection_to(&mut self, frame: usize) {
        let Some(anchor) = self.drag_anchor else {
            return;
        };
        let selection = Selection::new(anchor, frame, self.take_frames());
        self.selection = (!selection.is_empty()).then_some(selection);
        self.sync_gain_readout();
    }

    /// Release the drag: a click seeks and clears, a real drag keeps a selection of at least
    /// 10 ms (EDT-02, EDT-03, EDT-11).
    fn finish_selection(&mut self, click: bool, click_frame: usize) {
        let anchor = self.drag_anchor.take();
        if click {
            self.selection = None;
            self.seek_frames(click_frame);
            self.sync_gain_readout();
            return;
        }
        if anchor.is_none() {
            return;
        }
        let Some(mut selection) = self.selection else {
            return;
        };
        let min_frames =
            ((MIN_SELECTION_MS / 1000.0) * f64::from(self.sample_rate)).ceil() as usize;
        if selection.len() < min_frames {
            let total = self.take_frames();
            selection = Selection::new(
                selection.start,
                (selection.start + min_frames).min(total),
                total,
            );
        }
        self.selection = (!selection.is_empty()).then_some(selection);
        self.sync_gain_readout();
    }

    /// Clear the selection (Esc, or a click on the waveform).
    fn clear_selection(&mut self) {
        self.selection = None;
        self.sync_gain_readout();
    }

    /// Whether a take is loaded and has at least one frame.
    fn has_take(&self) -> bool {
        self.loaded.is_ok() && self.take_frames() > 0
    }

    /// Whether `action` can run now (EDT-12/14/26).
    fn action_enabled(&self, action: EditAction) -> bool {
        action.enabled(
            self.has_take(),
            self.selection.filter(|selection| !selection.is_empty()),
        )
    }

    /// The range an edit acts on: the selection when there is one, otherwise the whole take
    /// (EDT-14). Trim, delete and silence only ever get a non-empty selection because they are
    /// disabled without one.
    fn edit_range(&self) -> Option<Range> {
        let total = self.take_frames();
        if total == 0 {
            return None;
        }
        let (start, end) = match self.selection.filter(|selection| !selection.is_empty()) {
            Some(selection) => (selection.start.min(total), selection.end.min(total)),
            None => (0, total),
        };
        (end > start).then_some(Range::new(start, end))
    }

    /// Run one toolbar action. Returns its toast message, or `None` when it is disabled.
    fn apply_action(&mut self, action: EditAction) -> Option<String> {
        if !self.action_enabled(action) {
            return None;
        }
        if action == EditAction::Trim {
            return self.trim();
        }
        let range = self.edit_range()?;
        let rate = f64::from(self.sample_rate.max(1));
        let seconds = range.len() as f64 / rate;
        let (edit, after, message) = match action {
            EditAction::FadeIn => (
                Edit::FadeIn { range },
                KEEP_VIEW,
                "Fade in applied".to_owned(),
            ),
            EditAction::FadeOut => (
                Edit::FadeOut { range },
                KEEP_VIEW,
                "Fade out applied".to_owned(),
            ),
            EditAction::Normalize => (
                Edit::Normalize {
                    range,
                    target: db_to_linear(NORMALIZE_TARGET_DB),
                },
                KEEP_VIEW,
                "Normalized to −1.0 dBFS".to_owned(),
            ),
            EditAction::Delete => (
                Edit::Delete { range },
                CLEAR_SELECTION,
                format!("Deleted {seconds:.1} s"),
            ),
            EditAction::Silence => (
                Edit::Silence { range },
                KEEP_VIEW,
                format!("Silenced {seconds:.1} s"),
            ),
            EditAction::Trim => unreachable!("trim is handled above"),
        };
        self.commit(vec![edit], after);
        Some(message)
    }

    /// EDT-12: remove everything outside the selection as one undo step, move the playhead to
    /// 0, clear the selection and refit.
    fn trim(&mut self) -> Option<String> {
        let selection = self.selection.filter(|selection| !selection.is_empty())?;
        let total = self.take_frames();
        if total == 0 {
            return None;
        }
        let start = selection.start.min(total);
        let end = selection.end.min(total);
        if end <= start {
            return None;
        }
        let edits = trim_edits(start, end, total);
        if edits.is_empty() {
            // Selecting the whole take trims nothing: no edit, toast or undo step.
            return None;
        }
        let seconds = (end - start) as f64 / f64::from(self.sample_rate.max(1));
        self.commit(edits, TRIM_VIEW);
        Some(format!("Trimmed {seconds:.1} s"))
    }

    /// Commit `edits` as one action, refresh the take and settle the view state. The project
    /// stores the whole group behind one undo snapshot (EDT-12), so the 100-state cap counts
    /// the action once.
    fn commit(&mut self, edits: Vec<Edit>, after: AfterEdit) {
        if edits.is_empty() {
            return;
        }
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        loaded.project.push_group(&edits);
        if after.clear_selection {
            self.selection = None;
        }
        self.refresh_take();
        if after.playhead_zero {
            self.seek_frames(0);
        }
        if after.refit {
            self.zoom_fit();
        }
        self.gain_db = self.current_gain_db();
    }

    /// EDT-19: apply the difference between the slider and the gain already baked into the
    /// target range, so dragging the slider does not compound. Returns its toast message.
    fn commit_gain(&mut self) -> Option<String> {
        let range = self.gain_range()?;
        if range.is_empty() {
            return None;
        }
        let target = clamp_gain_db(self.gain_db);
        let current = self.gain_db_for(range);
        let delta = round_gain_db(target - current);
        self.gain_db = target;
        if delta.abs() < 0.05 {
            self.gain_db = current;
            return None;
        }
        self.commit(vec![Edit::Gain { range, db: delta }], KEEP_VIEW);
        self.gain_db = self.gain_db_for(range);
        Some(if self.gain_db.abs() < 0.05 {
            "Clip gain reset".to_owned()
        } else {
            format!("Clip gain {}", format_gain_db(self.gain_db))
        })
    }

    /// Start a gain drag: remember the value so a cancelled drag can restore it.
    fn begin_gain_drag(&mut self) {
        self.gain_drag_start = self.gain_db;
    }

    /// Show a gain drag's live value (the waveform is not re-rendered until release).
    fn preview_gain(&mut self, fraction: f32) {
        self.gain_db = gain_from_fraction(fraction);
    }

    /// End a gain drag. A cancelled drag restores the start; a real one commits once and
    /// returns its toast message (EDT-19).
    fn finish_gain_drag(&mut self, cancelled: bool) -> Option<String> {
        if cancelled {
            self.gain_db = self.gain_drag_start;
            None
        } else {
            self.commit_gain()
        }
    }

    /// Re-render the project, rebuild the peaks, update the take length and sync playback.
    /// This is what makes a changed take visible and audible (MOD-02).
    fn refresh_take(&mut self) {
        let rendered = match self.loaded.as_ref() {
            Ok(loaded) => loaded.project.render(),
            Err(_) => return,
        };
        let mono = mono_samples(&rendered);
        self.sample_rate = rendered.sample_rate;
        self.channels = rendered.channels;
        self.duration_secs = rendered.duration_secs();
        self.take_version = self.take_version.wrapping_add(1);
        if let Ok(loaded) = &mut self.loaded {
            loaded.peaks = Peaks::build(mono.as_ref(), rendered.sample_rate);
            let Loaded {
                project, playback, ..
            } = loaded;
            match playback {
                Playback::Device(output) => {
                    output.sync(project);
                }
                Playback::Silent(player) => {
                    player.sync(project);
                }
                Playback::Unavailable => {}
            }
        }
        self.last_poll = None;
    }

    /// The range the clip-gain slider targets: the selection, or the whole take without one
    /// (EDT-19). `None` for an empty take.
    fn gain_range(&self) -> Option<Range> {
        let total = self.take_frames();
        if total == 0 {
            return None;
        }
        Some(
            match self.selection.filter(|selection| !selection.is_empty()) {
                Some(selection) => Range::new(selection.start.min(total), selection.end.min(total)),
                None => Range::new(0, total),
            },
        )
    }

    /// The gain baked into `range` (EDT-19): the sum of `Gain` edits whose range equals it.
    /// Scoping the sum to the slider's target range means a selection gain never leaks into
    /// the whole-take readout, and the value shown is exactly what the next apply targets.
    fn gain_db_for(&self, range: Range) -> f32 {
        let Ok(loaded) = &self.loaded else {
            return 0.0;
        };
        let sum = loaded
            .project
            .edits()
            .iter()
            .filter_map(|edit| match edit {
                Edit::Gain {
                    range: edit_range,
                    db,
                } if *edit_range == range => Some(*db),
                _ => None,
            })
            .sum();
        clamp_gain_db(sum)
    }

    /// The gain the slider shows: the gain baked into its current target range.
    fn current_gain_db(&self) -> f32 {
        self.gain_range()
            .map_or(0.0, |range| self.gain_db_for(range))
    }

    /// Re-read the slider from the current target range (after the selection or take moved).
    fn sync_gain_readout(&mut self) {
        self.gain_db = self.current_gain_db();
    }

    fn can_undo(&self) -> bool {
        self.loaded
            .as_ref()
            .is_ok_and(|loaded| loaded.project.can_undo())
    }

    fn can_redo(&self) -> bool {
        self.loaded
            .as_ref()
            .is_ok_and(|loaded| loaded.project.can_redo())
    }

    /// EDT-28: undo one action. A grouped trim is one project state, so this is one step.
    fn undo_step(&mut self) -> bool {
        let Ok(loaded) = &mut self.loaded else {
            return false;
        };
        if !loaded.project.undo() {
            return false;
        }
        self.toast = None;
        self.after_history_change();
        true
    }

    /// EDT-28: redo the last undone action.
    fn redo_step(&mut self) -> bool {
        let Ok(loaded) = &mut self.loaded else {
            return false;
        };
        if !loaded.project.redo() {
            return false;
        }
        self.toast = None;
        self.after_history_change();
        true
    }

    /// Settle view state after undo/redo. Selection and playhead survive, clamped to the take
    /// (MOD-05: they are not part of the history).
    fn after_history_change(&mut self) {
        self.refresh_take();
        let total = self.take_frames();
        if let Some(selection) = self.selection
            && (selection.end > total || selection.start >= total)
        {
            self.selection = None;
        }
        if self.position_frames() > total {
            self.seek_frames(total);
        }
        self.gain_db = self.current_gain_db();
    }

    /// Replace the bottom-left toast (GLB-02: one at a time).
    fn show_toast(&mut self, message: String, until: f64) {
        self.toast = Some(Toast { message, until });
    }

    /// Stop at the selection's out point (EDT-21). Returns whether playback was stopped.
    fn stop_at_selection_end(&mut self) -> bool {
        let Some(selection) = self.selection else {
            return false;
        };
        if selection.is_empty() || !self.is_playing() {
            return false;
        }
        if self.position_frames() < selection.end {
            return false;
        }
        let end = selection.end;
        let secs = end as f64 / f64::from(self.sample_rate);
        let Ok(loaded) = &mut self.loaded else {
            return false;
        };
        match &mut loaded.playback {
            Playback::Device(output) => {
                output.pause();
                output.seek_secs(secs);
            }
            Playback::Silent(player) => {
                player.transport_mut().pause();
                player.transport_mut().seek_frames(end);
            }
            Playback::Unavailable => {}
        }
        true
    }

    /// Set the state a `--snap` scene needs: a visible selection with the playhead at its in
    /// point, at 100% zoom.
    pub fn set_scene_selection(&mut self) {
        let total = self.take_frames();
        if total == 0 || self.sample_rate == 0 {
            return;
        }
        let rate = f64::from(self.sample_rate);
        let start = (8.4 * rate).round() as usize;
        let end = (24.6 * rate).round() as usize;
        let selection = Selection::new(start, end, total);
        if selection.is_empty() {
            return;
        }
        self.selection = Some(selection);
        self.zoom_percent = 100.0;
        self.view = View::full(self.duration_secs);
        self.seek_frames(selection.start);
        self.sync_gain_readout();
    }

    /// A `--scene trim` hook: select the EDT-12 demo range, trim, and keep the toast up so a
    /// headless snapshot shows the edited take with its undo notice.
    pub fn scene_trim(&mut self) {
        self.set_scene_selection();
        if let Some(message) = self.trim() {
            self.show_toast(message, f64::INFINITY);
        }
    }

    /// The real output-device error from the last Play attempt, if any.
    fn device_error(&self) -> Option<&str> {
        self.loaded
            .as_ref()
            .ok()
            .and_then(|loaded| loaded.device_error.as_deref())
    }

    /// Dismiss the inline device error (the playhead stays stopped).
    fn clear_device_error(&mut self) {
        if let Ok(loaded) = &mut self.loaded {
            loaded.device_error = None;
        }
    }

    /// Whether `R` asked the shell to return to Record.
    pub fn leave_requested(&self) -> bool {
        self.leave
    }

    fn is_playing(&self) -> bool {
        match self.loaded.as_ref() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) => output.is_playing(),
            Ok(Loaded {
                playback: Playback::Silent(player),
                ..
            }) => player.transport().is_playing(),
            _ => false,
        }
    }

    fn position_frames(&self) -> usize {
        match self.loaded.as_ref() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) => output.position_frames(),
            Ok(Loaded {
                playback: Playback::Silent(player),
                ..
            }) => player.transport().position_frames(),
            _ => 0,
        }
    }

    /// The transport time in seconds.
    fn position_secs(&self) -> f64 {
        match self.loaded.as_ref() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) => output.position_secs(),
            Ok(Loaded {
                playback: Playback::Silent(player),
                ..
            }) => player.transport().position_secs(self.sample_rate),
            _ => 0.0,
        }
    }

    /// Space or the play button: toggle playback.
    ///
    /// A window opens the output device on the first Play and routes every later command through
    /// it. When the device cannot open, the playhead stays stopped at the same position and the
    /// real error is shown inline.
    fn toggle(&mut self) {
        if !self.is_playing() {
            let start = play_start_frame(self.position_frames(), self.selection);
            if start != self.position_frames() {
                self.seek_frames(start);
            }
        }
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        let Loaded {
            playback,
            project,
            device_error,
            ..
        } = loaded;
        match playback {
            Playback::Device(output) => {
                output.toggle();
                *device_error = None;
            }
            Playback::Silent(player) => {
                if self.silent {
                    player.transport_mut().toggle();
                    self.last_poll = None;
                    return;
                }

                // Open the device lazily. Move the silent player out so `playback` stays valid.
                let position = player.transport().position_frames();
                let Playback::Silent(player) = std::mem::replace(playback, Playback::Unavailable)
                else {
                    return;
                };
                match Output::new(player) {
                    Ok(output) => {
                        output.play();
                        *playback = Playback::Device(Box::new(output));
                        *device_error = None;
                    }
                    Err(error) => {
                        let mut player = Player::new(project);
                        player.transport_mut().seek_frames(position);
                        *playback = Playback::Silent(player);
                        *device_error = Some(error.to_string());
                    }
                }
                self.last_poll = None;
            }
            Playback::Unavailable => {}
        }
    }

    /// Advance silent playback by `elapsed` seconds. Device playback advances in the output
    /// callback instead, so this is a no-op once a device is open.
    fn advance(&mut self, elapsed: f64) {
        let State {
            loaded,
            scratch,
            sample_rate,
            selection,
            ..
        } = self;
        let Ok(Loaded {
            playback: Playback::Silent(player),
            ..
        }) = loaded
        else {
            return;
        };
        if !player.transport().is_playing() {
            return;
        }
        let channels = usize::from(player.transport().channels()).max(1);
        let mut frames = (elapsed * f64::from(*sample_rate)).round() as usize;
        if let Some(selection) = *selection {
            let position = player.transport().position_frames();
            frames = if position < selection.end {
                frames.min(selection.end - position)
            } else {
                0
            };
        }
        if frames == 0 {
            return;
        }
        scratch.clear();
        scratch.resize(frames.saturating_mul(channels), 0.0);
        player.pull(scratch);
        if scratch.capacity() > 64 * 1024 {
            scratch.shrink_to(0);
        }
        let _ = self.stop_at_selection_end();
    }
}

/// A window that can show the Edit screen: the edit state itself, or the app shell.
pub trait Host: 'static {
    /// The edit state, when the Edit screen owns the window.
    fn edit_state(&self) -> Option<&State>;
    /// The edit state mutably, when the Edit screen owns the window.
    fn edit_state_mut(&mut self) -> Option<&mut State>;
    /// Leave this take and return to the Record screen.
    fn leave_edit(&mut self) {}
}

impl Host for State {
    fn edit_state(&self) -> Option<&State> {
        Some(self)
    }

    fn edit_state_mut(&mut self) -> Option<&mut State> {
        Some(self)
    }
}

/// Poll the transport: while playing, pull the frames that elapsed so the playhead follows
/// [`aura_audio::Transport::position_frames`] rather than a wall clock (EDT-07).
pub fn poll(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    if state.toast.as_ref().is_some_and(|toast| now >= toast.until) {
        state.toast = None;
        changed = true;
    }
    let elapsed = state.last_poll.map_or(0.0, |last| (now - last).max(0.0));
    state.last_poll = Some(now);
    if !state.is_playing() {
        return changed;
    }

    state.advance(elapsed);
    if state.stop_at_selection_end() {
        return true;
    }
    tx.wake_after(POLL_INTERVAL);
    true
}

/// Run an action and show its toast (GLB-02). A disabled action leaves everything alone.
fn run_action(state: &mut State, action: EditAction, tx: &mut Tx) {
    if let Some(message) = state.apply_action(action) {
        state.show_toast(message, tx.clock() + TOAST_SECS);
        tx.wake_after(Duration::from_secs(6));
    }
}

/// `Space` toggles playback (EDT-21); `R` asks the shell to return to Record (EDT-23). Editing
/// shortcuts follow the map in 03 § Keyboard.
pub fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.text_focused() {
        return false;
    }
    let bare = !event.mods.cmd
        && !event.mods.ctrl
        && !event.mods.alt
        && !event.mods.logo
        && !event.mods.shift;
    let no_command = !event.mods.cmd && !event.mods.ctrl && !event.mods.alt && !event.mods.logo;

    match &event.key {
        Key::Text(typed) if typed == " " && bare => {
            if !tx.key_repeat() {
                state.toggle();
            }
            true
        }
        Key::Text(typed)
            if typed.eq_ignore_ascii_case("z")
                && event.mods.ctrl
                && !event.mods.alt
                && !event.mods.logo =>
        {
            if !tx.key_repeat() {
                if event.mods.shift {
                    state.redo_step();
                } else {
                    state.undo_step();
                }
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("z") && event.mods.shift && no_command => {
            if !tx.key_repeat() {
                state.zoom_to_selection();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("t") && no_command => {
            if !tx.key_repeat() {
                run_action(state, EditAction::Trim, tx);
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("f") && no_command => {
            if !tx.key_repeat() {
                let action = if event.mods.shift {
                    EditAction::FadeOut
                } else {
                    EditAction::FadeIn
                };
                run_action(state, action, tx);
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("n") && no_command => {
            if !tx.key_repeat() {
                run_action(state, EditAction::Normalize, tx);
            }
            true
        }
        Key::Delete if bare => {
            if !tx.key_repeat() {
                run_action(state, EditAction::Delete, tx);
            }
            true
        }
        Key::Backspace if bare => {
            if !tx.key_repeat() {
                run_action(state, EditAction::Silence, tx);
            }
            true
        }
        Key::Text(typed) if (typed == "+" || typed == "=") && no_command => {
            if !tx.key_repeat() {
                state.zoom_step(true);
            }
            true
        }
        Key::Text(typed) if (typed == "-" || typed == "_") && no_command => {
            if !tx.key_repeat() {
                state.zoom_step(false);
            }
            true
        }
        Key::Text(typed) if typed == "0" && bare => {
            if !tx.key_repeat() {
                state.zoom_fit();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("r") && no_command => {
            if !tx.key_repeat() {
                state.leave = true;
            }
            true
        }
        Key::Escape if bare => {
            if !tx.key_repeat() {
                if state.zoom_menu {
                    state.zoom_menu = false;
                } else {
                    state.clear_selection();
                }
            }
            true
        }
        _ => false,
    }
}

/// One Edit page: title bar, toolbar, ruler, waveform canvas and transport.
pub fn view<S: Host>(shell: &S, dark: Option<bool>, cx: &mut Cx<S>) -> El {
    let Some(state) = shell.edit_state() else {
        return el();
    };
    let theme = Theme::of(dark.unwrap_or(cx.system_dark()));
    let bar = title_bar::<S>(
        &theme,
        cx.is_maximized(),
        chip(&theme, ChipTone::Neutral, &state.monitor_label(), false),
        true,
    );

    let body = match &state.loaded {
        Ok(_) => ready_body::<S>(state, &theme, cx),
        Err(message) => error_body::<S>(state, &theme, message),
    };

    let mut root = col()
        .w_full()
        .h_full()
        .fill(theme.canvas)
        .child(bar)
        .child(body);
    if state.zoom_menu {
        root = root
            .child(zoom_scrim::<S>(&theme))
            .child(zoom_popover::<S>(state, &theme));
    }
    if let Some(toast) = &state.toast {
        // Bottom-left over the canvas, clear of the transport bar so the timecode stays visible.
        root = root.child(
            el().pin(
                Some(space::XL),
                None,
                None,
                Some(TRANSPORT_HEIGHT + space::MD),
            )
            .child(toast_notice::<S>(&theme, &toast.message)),
        );
    }
    root
}

/// The bottom-left edit toast: its Undo action is a real button that undoes the action that
/// raised it; the message itself is inert (GLB-02).
fn toast_notice<S: Host>(t: &Theme, message: &str) -> El {
    toast_action(t, message, "Undo", Some("Ctrl+Z"), |s: &mut S| {
        if let Some(state) = s.edit_state_mut() {
            state.undo_step();
        }
    })
}

/// The loaded screen: toolbar, timeline (ruler + waveform) and transport.
fn ready_body<S: Host>(state: &State, t: &Theme, cx: &mut Cx<S>) -> El {
    let (width, height) = cx
        .layout_size("waveform")
        .map_or((FALLBACK_WIDTH, FALLBACK_HEIGHT), |[w, h]| (w, h));
    let peaks = state.peaks().expect("ready body only draws a loaded take");
    let view = state.current_view();
    let total_frames = state.take_frames();
    let playhead = playhead_x_in_view(state.position_frames(), state.sample_rate, view, width);

    // The waveform and ruler depend only on the take, the visible window, the laid-out size and
    // the theme. Memos keep them from rebuilding every poll; only the playhead and selection
    // below change per frame.
    let take_version = (
        width.to_bits(),
        height.to_bits(),
        t.dark,
        state.sample_rate,
        state.duration_secs.to_bits(),
        state.take_version,
        state.path.as_os_str(),
        view.start_secs.to_bits(),
        view.end_secs.to_bits(),
    );
    let wave = memo("waveform", take_version, || {
        canvas(waveform_shape(
            peaks, view, width, height, t.waveform, t.hairline,
        ))
        .key("waveform")
        .w_full()
        .h_full()
    });
    let ruler = memo(
        "edit-ruler",
        (
            width.to_bits(),
            t.dark,
            view.start_secs.to_bits(),
            view.end_secs.to_bits(),
            state.take_version,
            state.path.as_os_str(),
        ),
        || ruler_strip::<S>(t, view, width),
    );
    let triangle = playhead_triangle_x(playhead, width);
    let playhead_secs = state.position_secs();
    let playhead_in_view =
        view.span() <= 0.0 || (playhead_secs >= view.start_secs && playhead_secs <= view.end_secs);

    let mut lane = row()
        .key("waveform-lane")
        .w_full()
        .grow(1.0)
        .fill(t.surface)
        .cursor(Cursor::Crosshair);

    // The selection sits under the ink so the take stays readable; its edges stay on top.
    let mut selection_edges = Vec::new();
    if let Some(selection) = state.selection {
        let rate = f64::from(state.sample_rate);
        if rate > 0.0 && !selection.is_empty() {
            let start = selection.start as f64 / rate;
            let end = selection.end as f64 / rate;
            let x0 = view.time_to_x(start, width).clamp(0.0, width);
            let x1 = view.time_to_x(end, width).clamp(0.0, width);
            if x1 > x0 {
                lane = lane.child(
                    el().key("selection-band")
                        .size(x1 - x0, 0.0)
                        .h_full()
                        .absolute(x0, 0.0)
                        .fill(t.selection_tint),
                );
                selection_edges.push(("selection-in", x0));
                selection_edges.push((
                    "selection-out",
                    (x1 - 1.0).clamp(0.0, (width - 1.0).max(0.0)),
                ));
            }
        }
    }

    lane = lane.child(wave);
    for (key, x) in selection_edges {
        lane = lane.child(
            el().key(key)
                .w(1.0)
                .h_full()
                .absolute(x, 0.0)
                .fill(t.signal),
        );
    }
    if playhead_in_view {
        lane = lane
            .child(
                el().key("playhead-line")
                    .w(1.0)
                    .h_full()
                    .absolute(playhead, 0.0)
                    .fill(t.signal),
            )
            .child(
                el().key("playhead-triangle")
                    .size(11.0, 8.0)
                    .absolute(triangle, 0.0)
                    .cursor(Cursor::ResizeEw)
                    .on_drag(move |s: &mut S, d, _tx| {
                        let Some(state) = s.edit_state_mut() else {
                            return;
                        };
                        let x = (triangle + d.x).clamp(0.0, width);
                        let frame = frame_at_time(
                            view.x_to_time(x, width),
                            state.sample_rate,
                            total_frames,
                        );
                        state.seek_frames(frame);
                    })
                    .shape(Shape::new().fill([[0.0, 0.0], [11.0, 0.0], [5.5, 8.0]], t.signal)),
            );
    }
    lane = lane.on_drag(move |s: &mut S, d, _tx| {
        let Some(state) = s.edit_state_mut() else {
            return;
        };
        let sample_rate = state.sample_rate;
        let frame_at = |x: f32| frame_at_time(view.x_to_time(x, width), sample_rate, total_frames);
        match d.phase {
            Phase::Down => state.begin_selection(frame_at(d.x)),
            Phase::Move => {
                state.note_drag_travel(d.dx.hypot(d.dy));
                if (d.x - d.start_x).abs() >= CLICK_SLOP {
                    state.drag_selection_to(frame_at(d.x));
                }
            }
            Phase::Up => {
                state.note_drag_travel(d.dx.hypot(d.dy));
                if d.cancelled() {
                    state.drag_anchor = None;
                    state.selection = None;
                } else if state.drag_max_travel < CLICK_SLOP {
                    state.finish_selection(true, frame_at(d.start_x));
                } else {
                    state.drag_selection_to(frame_at(d.x));
                    state.finish_selection(false, 0);
                }
            }
        }
    });

    let mut body = col()
        .w_full()
        .grow(1.0)
        .fill(t.canvas)
        .child(toolbar::<S>(state, t));
    if let Some(message) = state.device_error() {
        body = body.child(device_error_row::<S>(t, message));
    }

    body.child(
        col()
            .w_full()
            .grow(1.0)
            .px(space::LG)
            .child(ruler)
            .child(lane),
    )
    .child(transport_bar::<S>(state, t))
}

/// The docked toolbar: take name, format chip, the selection readout, zoom, undo/redo, the
/// edit actions (EDT-12/13/14/26) and the way back to Record (EDT-23, EDT-25). Disabled
/// actions have no handler, so nothing looks live that is not.
fn toolbar<S: Host>(state: &State, t: &Theme) -> El {
    let mut bar = row()
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .px(space::LG)
        .gap(space::MD)
        .items_center()
        .fill(t.surface_subtle)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.hairline)
        .child(
            text(state.file_name())
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.text),
        )
        .child(chip(t, ChipTone::Neutral, &state.monitor_label(), false));

    bar = bar.child(
        text(state.selection_readout().unwrap_or_default())
            .key("selection-readout")
            .nowrap()
            .font(t.mono(12.0, 500.0))
            .color(t.text),
    );

    let at_min = state.zoom_percent <= MIN_ZOOM + 1e-9;
    let at_max = state.zoom_percent >= MAX_ZOOM - 1e-9;
    let mut zoom_out = button_icon(t, "−", "Zoom out", Some("−"), at_min);
    if !at_min {
        zoom_out = zoom_out.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.zoom_step(false);
            }
        });
    }
    let mut zoom_in = button_icon(t, "+", "Zoom in", Some("+"), at_max);
    if !at_max {
        zoom_in = zoom_in.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.zoom_step(true);
            }
        });
    }
    let zoom_label = row()
        .key("zoom-trigger")
        .h(28.0)
        .px(space::SM)
        .center()
        .radius(radius::SM)
        .fill(t.surface.alpha(0.0))
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .role("button")
        .label("Zoom")
        .help("Zoom")
        .child(
            text(format!("{:.0}%", state.zoom_percent))
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text),
        )
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.zoom_menu = !state.zoom_menu;
            }
        });

    bar.child(
        row()
            .gap(2.0)
            .items_center()
            .child(zoom_out)
            .child(zoom_label)
            .child(zoom_in),
    )
    .child(el().grow(1.0))
    .child(
        row()
            .gap(space::XS)
            .items_center()
            .child(history_button::<S>(
                t,
                "↶",
                "Undo",
                "Ctrl+Z",
                state.can_undo(),
                false,
            ))
            .child(history_button::<S>(
                t,
                "↷",
                "Redo",
                "Ctrl+Shift+Z",
                state.can_redo(),
                true,
            )),
    )
    .child(el().w(1.0).h(20.0).fill(t.hairline))
    .child(
        row()
            .gap(space::XS)
            .items_center()
            .child(action_button::<S>(t, state, EditAction::Trim))
            .child(action_button::<S>(t, state, EditAction::FadeIn))
            .child(action_button::<S>(t, state, EditAction::FadeOut))
            .child(action_button::<S>(t, state, EditAction::Normalize))
            .child(action_button::<S>(t, state, EditAction::Delete))
            .child(action_button::<S>(t, state, EditAction::Silence)),
    )
    .child(el().w(1.0).h(20.0).fill(t.hairline))
    .child(
        button_with_icon(t, "●", "Record", false)
            .help("Start a new recording — this take stays saved")
            .help_keys(["R"])
            .on_press(|s: &mut S| s.leave_edit()),
    )
}

/// One compact toolbar action. A disabled trim/delete/silence says why (EDT-12, EDT-26).
fn action_button<S: Host>(t: &Theme, state: &State, action: EditAction) -> El {
    let enabled = state.action_enabled(action);
    let mut button = button_icon(
        t,
        action.glyph(),
        action.label(),
        Some(action.shortcut()),
        !enabled,
    );
    if enabled {
        button = button.on_press_tx(move |s: &mut S, tx| {
            if let Some(state) = s.edit_state_mut() {
                run_action(state, action, tx);
            }
        });
    } else if action.needs_selection() {
        button = button.help("Select a range first");
    }
    button
}

/// A toolbar undo or redo button, live only when the history has a step (EDT-28).
fn history_button<S: Host>(
    t: &Theme,
    glyph: &str,
    label: &str,
    shortcut: &str,
    enabled: bool,
    redo: bool,
) -> El {
    let mut button = button_icon(t, glyph, label, Some(shortcut), !enabled);
    if enabled {
        button = button.on_press_tx(move |s: &mut S, _tx| {
            if let Some(state) = s.edit_state_mut() {
                if redo {
                    state.redo_step();
                } else {
                    state.undo_step();
                }
            }
        });
    }
    button
}

/// One row of the zoom popover. Disabled rows have no handler, so nothing looks live that is not.
fn zoom_menu_row<S: Host>(
    t: &Theme,
    label: &str,
    enabled: bool,
    action: impl Fn(&mut State) + 'static,
) -> El {
    let mut row = row()
        .h(32.0)
        .w_full()
        .px(space::SM)
        .items_center()
        .radius(radius::SM)
        .fill(t.surface.alpha(0.0))
        .role("button")
        .label(label)
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if enabled {
        row = row
            .hover_fill(t.surface_subtle)
            .press_fill(t.neutral_90)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
            .on_press(move |s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    action(state);
                    state.zoom_menu = false;
                }
            });
    } else {
        row = row.disabled(true).opacity(0.4);
    }
    row
}

/// The small popover under the zoom percentage (EDT-25).
fn zoom_popover<S: Host>(state: &State, t: &Theme) -> El {
    let has_selection = state.selection.is_some();
    popover(
        t,
        col()
            .w(200.0)
            .gap(2.0)
            .child(zoom_menu_row::<S>(t, "Fit", true, State::zoom_fit))
            .child(zoom_menu_row::<S>(t, "100%", true, |state| {
                state.zoom_to(100.0)
            }))
            .child(zoom_menu_row::<S>(
                t,
                "Zoom to selection",
                has_selection,
                State::zoom_to_selection,
            )),
    )
    .w(216.0)
    .anchored("zoom-trigger", Side::Bottom, Align::End, 6.0)
}

/// A transparent cover that closes the zoom popover on a click anywhere else.
fn zoom_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.zoom_menu = false;
            }
        })
}

/// The real output-device failure, shown inline with one recovery action (nothing pretends to
/// play while it is up).
fn device_error_row<S: Host>(t: &Theme, message: &str) -> El {
    row()
        .w_full()
        .padding(space::SM + 4.0)
        .gap(space::MD)
        .items_center()
        .fill(t.error_tint)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.error)
        .role("alert")
        .label(message)
        .child(
            text(message)
                .wrap()
                .grow(1.0)
                .font(t.ui(14.0, 400.0))
                .color(t.error),
        )
        .child(button_secondary(t, "Dismiss", false).on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.clear_device_error();
            }
        }))
}

/// The ruler strip: a tick and `M:SS(.d)` label per step inside the visible window. Pressing or
/// dragging on it seeks (EDT-01).
fn ruler_strip<S: Host>(t: &Theme, view: View, width: f32) -> El {
    let mut rail = el()
        .w_full()
        .h(RULER_HEIGHT)
        .fill(t.canvas)
        .cursor(Cursor::Pointer)
        .on_drag(move |s: &mut S, d, _tx| {
            let Some(state) = s.edit_state_mut() else {
                return;
            };
            let frame = frame_at_time(
                view.x_to_time(d.x, width),
                state.sample_rate,
                state.take_frames(),
            );
            state.seek_frames(frame);
        });
    for tick in ruler_ticks_view(view.start_secs, view.end_secs, width) {
        let x = tick.x.clamp(0.0, (width - 1.0).max(0.0));
        let label_x = (tick.x - 24.0).clamp(0.0, (width - 48.0).max(0.0));
        rail = rail
            .child(
                el().w(1.0)
                    .h(5.0)
                    .absolute(x, RULER_HEIGHT - 6.0)
                    .fill(t.hairline),
            )
            .child(
                text(tick.label)
                    .nowrap()
                    .w(48.0)
                    .align(Align::Center)
                    .absolute(label_x, 2.0)
                    .font(t.mono(12.0, 500.0))
                    .color(t.text_muted),
            );
    }
    rail
}

/// The bottom transport bar: play/pause, the mono timecode and clip gain (EDT-19). Zoom lives
/// in the toolbar.
fn transport_bar<S: Host>(state: &State, t: &Theme) -> El {
    row()
        .w_full()
        .h(TRANSPORT_HEIGHT)
        .px(space::LG)
        .gap(space::MD)
        .items_center()
        .fill(t.canvas)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.hairline)
        .child(play_button::<S>(t, state.is_playing()))
        .child(
            text(format_timecode(state.position_secs()))
                .nowrap()
                .font(t.mono(22.0, 500.0))
                .color(t.text),
        )
        .child(el().grow(1.0))
        .child(gain_control::<S>(state, t))
}

/// The clip-gain control (EDT-19): a 120 pt rail from −24 to +12 dB, a mono readout and a
/// tooltip. Dragging commits once on release; the wheel nudges 0.5 dB; double-click resets to
/// 0 dB. Every commit is one undo step.
fn gain_control<S: Host>(state: &State, t: &Theme) -> El {
    const WIDTH: f32 = 120.0;
    const KNOB: f32 = 12.0;
    let enabled = state.has_take();
    let fraction = gain_fraction(state.gain_db);
    let knob_x = fraction * (WIDTH - KNOB);

    let mut track = el()
        .size(WIDTH, 20.0)
        .fill(t.surface.alpha(0.0))
        .role("slider")
        .label("Clip gain")
        .help("Clip gain")
        .range_value(state.gain_db as f64, GAIN_MIN_DB as f64, GAIN_MAX_DB as f64)
        .range_step(GAIN_STEP_DB as f64)
        .child(
            el().size(WIDTH, 4.0)
                .absolute(0.0, 8.0)
                .radius(radius::FULL)
                .fill(t.surface_subtle),
        )
        .child(
            el().size((fraction * WIDTH).max(0.0), 4.0)
                .absolute(0.0, 8.0)
                .radius(radius::FULL)
                .fill(t.text)
                .motion(MOTION),
        )
        .child(
            el().size(KNOB, KNOB)
                .absolute(knob_x, 4.0)
                .radius(radius::FULL)
                .fill(t.surface)
                .border(1.0, t.text)
                .motion(MOTION),
        );

    if enabled {
        track = track
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .on_drag(move |s: &mut S, d, tx| {
                let Some(state) = s.edit_state_mut() else {
                    return;
                };
                let fraction = ((d.x - KNOB * 0.5) / (WIDTH - KNOB)).clamp(0.0, 1.0);
                match d.phase {
                    Phase::Down => {
                        state.begin_gain_drag();
                        state.preview_gain(fraction);
                    }
                    Phase::Move => state.preview_gain(fraction),
                    Phase::Up => {
                        if let Some(message) = state.finish_gain_drag(d.cancelled()) {
                            state.show_toast(message, tx.clock() + TOAST_SECS);
                            tx.wake_after(Duration::from_secs(6));
                        }
                    }
                }
            })
            .on_double_press_tx(move |s: &mut S, tx| {
                let Some(state) = s.edit_state_mut() else {
                    return;
                };
                state.gain_db = 0.0;
                if let Some(message) = state.commit_gain() {
                    state.show_toast(message, tx.clock() + TOAST_SECS);
                    tx.wake_after(Duration::from_secs(6));
                }
            })
            .on_wheel(move |s: &mut S, e, tx| {
                let Some(state) = s.edit_state_mut() else {
                    return true;
                };
                let notches = if e.dy < 0.0 { 1.0 } else { -1.0 };
                if e.dy != 0.0 {
                    state.gain_db = nudge_gain_db(state.gain_db, notches);
                    if let Some(message) = state.commit_gain() {
                        state.show_toast(message, tx.clock() + TOAST_SECS);
                        tx.wake_after(Duration::from_secs(6));
                    }
                }
                true
            });
    } else {
        track = track.disabled(true).opacity(0.4);
    }

    row()
        .gap(space::SM)
        .items_center()
        .child(
            text("Gain")
                .nowrap()
                .font(t.ui(12.0, 500.0))
                .color(t.text_muted),
        )
        .child(track)
        .child(
            text(format_gain_db(state.gain_db))
                .nowrap()
                .w(56.0)
                .align(Align::End)
                .font(t.mono(12.0, 500.0))
                .color(t.text),
        )
}

/// The ink play/pause control (design: ink fill, paper glyph).
fn play_button<S: Host>(t: &Theme, playing: bool) -> El {
    let glyph = if playing {
        canvas(
            Shape::new()
                .rect([0.0, 0.0, 4.0, 16.0], t.canvas)
                .rect([9.0, 0.0, 4.0, 16.0], t.canvas),
        )
        .size(13.0, 16.0)
    } else {
        canvas(Shape::new().fill([[0.0, 0.0], [13.0, 8.0], [0.0, 16.0]], t.canvas)).size(13.0, 16.0)
    };

    el().size(40.0, 40.0)
        .radius(radius::SM)
        .center()
        .fill(t.text)
        .hover_fill(t.waveform)
        .press_fill(t.waveform)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .role("button")
        .label(if playing { "Pause" } else { "Play" })
        .help(if playing { "Pause" } else { "Play" })
        .help_keys(["Space"])
        .child(glyph)
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle();
            }
        })
}

/// The load-failure body: the real message, the attempted file and a way back to Record.
fn error_body<S: Host>(state: &State, t: &Theme, message: &str) -> El {
    col()
        .w_full()
        .grow(1.0)
        .items_center()
        .justify_center()
        .gap(space::MD)
        .child(
            row()
                .w(560.0)
                .padding(space::MD)
                .gap(space::MD)
                .items_center()
                .radius(radius::MD)
                .fill(t.error_tint)
                .border(1.0, t.error)
                .role("alert")
                .label(message)
                .child(
                    text(message)
                        .wrap()
                        .grow(1.0)
                        .font(t.ui(14.0, 400.0))
                        .color(t.error),
                ),
        )
        .child(
            text(state.path().display().to_string())
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        )
        .child(button_secondary(t, "Back to Record", false).on_press(|s: &mut S| s.leave_edit()))
}

// --- Pure helpers (unit tested without a device) -------------------------------------------

/// The take's visible time window, in seconds. Zoom and selection are view state, never saved
/// (04-engineering § Data model).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub start_secs: f64,
    pub end_secs: f64,
}

impl View {
    /// The whole take, or `0..0` before a take loads.
    pub fn full(duration_secs: f64) -> Self {
        let duration = if duration_secs.is_finite() && duration_secs > 0.0 {
            duration_secs
        } else {
            0.0
        };
        Self {
            start_secs: 0.0,
            end_secs: duration,
        }
    }

    /// The visible duration in seconds.
    pub fn span(&self) -> f64 {
        (self.end_secs - self.start_secs).max(0.0)
    }

    /// Map a take time to a point across `width`, clamped to the lane.
    pub fn time_to_x(&self, secs: f64, width: f32) -> f32 {
        if !(width.is_finite() && width > 0.0) || self.span() <= 0.0 || secs.is_nan() {
            return 0.0;
        }
        let fraction = ((secs - self.start_secs) / self.span()).clamp(0.0, 1.0);
        (fraction as f32) * width
    }

    /// Map a point across `width` back to a take time.
    pub fn x_to_time(&self, x: f32, width: f32) -> f64 {
        if !(width.is_finite() && width > 0.0) || x.is_nan() {
            return self.start_secs;
        }
        let fraction = f64::from(x.clamp(0.0, width)) / f64::from(width);
        self.start_secs + fraction * self.span()
    }

    /// Where `secs` sits in this window, `0` at the left edge and `1` at the right.
    pub fn fraction(&self, secs: f64) -> f64 {
        if self.span() <= 0.0 || secs.is_nan() {
            0.0
        } else {
            ((secs - self.start_secs) / self.span()).clamp(0.0, 1.0)
        }
    }
}

/// A selection is stored in frames normalized low-to-high (EDT-02, EDT-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: usize,
    pub end: usize,
}

impl Selection {
    /// Normalize `a..b` into a low-to-high range, clamped to the take. A drag right-to-left
    /// therefore produces the same range as a left-to-right one.
    pub fn new(a: usize, b: usize, total_frames: usize) -> Self {
        let a = a.min(total_frames);
        let b = b.min(total_frames);
        if a <= b {
            Self { start: a, end: b }
        } else {
            Self { start: b, end: a }
        }
    }

    /// Frames covered by the range.
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Whether the range covers no frames.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The in point in seconds.
    pub fn start_secs(&self, sample_rate: u32) -> f64 {
        self.start as f64 / f64::from(sample_rate.max(1))
    }

    /// The out point in seconds.
    pub fn end_secs(&self, sample_rate: u32) -> f64 {
        self.end as f64 / f64::from(sample_rate.max(1))
    }

    /// The midpoint in seconds.
    pub fn center_secs(&self, sample_rate: u32) -> f64 {
        (self.start_secs(sample_rate) + self.end_secs(sample_rate)) * 0.5
    }
}

/// An edit action from the toolbar or the keyboard (EDT-12/14/26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditAction {
    Trim,
    FadeIn,
    FadeOut,
    Normalize,
    Delete,
    Silence,
}

impl EditAction {
    /// Whether the action needs a selection (EDT-12, EDT-26); fade and normalize also run on
    /// the whole take (EDT-14).
    pub fn needs_selection(self) -> bool {
        matches!(self, Self::Trim | Self::Delete | Self::Silence)
    }

    /// Whether the action can run: every action needs a take, and these need a selection too.
    pub fn enabled(self, has_take: bool, selection: Option<Selection>) -> bool {
        if !has_take {
            return false;
        }
        let has_selection = selection.is_some_and(|selection| !selection.is_empty());
        !self.needs_selection() || has_selection
    }

    /// The action's name, used by the tooltip and accessibility label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Trim => "Trim",
            Self::FadeIn => "Fade in",
            Self::FadeOut => "Fade out",
            Self::Normalize => "Normalize",
            Self::Delete => "Delete",
            Self::Silence => "Silence",
        }
    }

    /// The compact toolbar glyph.
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Trim => "✂",
            Self::FadeIn => "In",
            Self::FadeOut => "Out",
            Self::Normalize => "N",
            Self::Delete => "Del",
            Self::Silence => "Sil",
        }
    }

    /// The keyboard shortcut shown in the tooltip.
    pub fn shortcut(self) -> &'static str {
        match self {
            Self::Trim => "T",
            Self::FadeIn => "F",
            Self::FadeOut => "Shift+F",
            Self::Normalize => "N",
            Self::Delete => "Delete",
            Self::Silence => "Backspace",
        }
    }
}

/// The two ripple deletes that trim a take to `start..end` (EDT-12), in the order the edit list
/// applies them: the head first (later frames shift left), then the tail. The result is exactly
/// the selected frames.
pub fn trim_edits(start: usize, end: usize, total: usize) -> Vec<Edit> {
    let start = start.min(total);
    let end = end.min(total);
    if end <= start {
        return Vec::new();
    }
    let mut edits = Vec::new();
    if start > 0 {
        edits.push(Edit::Delete {
            range: Range::new(0, start),
        });
    }
    // After the head delete, the kept selection ends at `end - start` in the shrunken take.
    let kept_end = end - start;
    let remaining = total - start;
    if kept_end < remaining {
        edits.push(Edit::Delete {
            range: Range::new(kept_end, remaining),
        });
    }
    edits
}

/// Clamp clip gain to EDT-19's range and round it to a tenth of a dB so the slider and the
/// readout agree. A non-finite value falls back to the 0 dB default.
pub fn clamp_gain_db(db: f32) -> f32 {
    if !db.is_finite() {
        return 0.0;
    }
    round_gain_db(db).clamp(GAIN_MIN_DB, GAIN_MAX_DB)
}

/// Round a gain to a tenth of a dB without clamping (used for deltas, which may exceed the
/// slider's own range while two in-range values differ).
pub fn round_gain_db(db: f32) -> f32 {
    if !db.is_finite() {
        return 0.0;
    }
    (db * 10.0).round() / 10.0
}

/// Nudge `current` by `notches` wheel steps of [`GAIN_STEP_DB`], clamped to EDT-19's range.
pub fn nudge_gain_db(current: f32, notches: f32) -> f32 {
    clamp_gain_db(clamp_gain_db(current) + notches * GAIN_STEP_DB)
}

/// `0.0 dB`, `+3.0 dB` or `−6.5 dB` for the clip-gain readout.
pub fn format_gain_db(db: f32) -> String {
    let db = clamp_gain_db(db);
    if db.abs() < 0.05 {
        "0.0 dB".to_owned()
    } else if db > 0.0 {
        format!("+{db:.1} dB")
    } else {
        format!("{db:.1} dB")
    }
}

/// Where clip gain sits on a 0–1 slider track (EDT-19).
pub fn gain_fraction(db: f32) -> f32 {
    let db = clamp_gain_db(db);
    ((db - GAIN_MIN_DB) / (GAIN_MAX_DB - GAIN_MIN_DB)).clamp(0.0, 1.0)
}

/// The clip gain at `fraction` of the slider track (EDT-19).
pub fn gain_from_fraction(fraction: f32) -> f32 {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    clamp_gain_db(GAIN_MIN_DB + fraction * (GAIN_MAX_DB - GAIN_MIN_DB))
}

/// dBFS to linear amplitude, e.g. −1.0 dBFS → 0.891.
fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

/// The visible window at `zoom_percent`, keeping the time at `anchor_secs` under the same
/// fraction of the lane. 100% is exactly the whole take; below 100% the take keeps the anchor
/// with blank space around it.
pub fn zoom_view(
    duration_secs: f64,
    zoom_percent: f64,
    anchor_secs: f64,
    anchor_fraction: f64,
) -> View {
    let duration = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        0.0
    };
    if duration <= 0.0 {
        return View::full(0.0);
    }
    let zoom = zoom_percent.clamp(MIN_ZOOM, MAX_ZOOM);
    let visible = duration * 100.0 / zoom;
    let fraction = anchor_fraction.clamp(0.0, 1.0);
    // 100% is Fit. Compare with a scale-aware tolerance so `duration * 100 / 100` never leaves
    // a fractional offset that shows blank space while the label still says 100%.
    if (visible - duration).abs() <= duration * 1e-9 {
        return View::full(duration);
    }
    if visible > duration {
        // Zoomed out past the take: keep the anchor under the same point, with blank space
        // around the take rather than silently re-centring it.
        let start = anchor_secs - fraction * visible;
        return View {
            start_secs: start,
            end_secs: start + visible,
        };
    }
    let start = (anchor_secs - fraction * visible).clamp(0.0, duration - visible);
    View {
        start_secs: start,
        end_secs: start + visible,
    }
}

/// The percentage that makes `view` fill the lane, clamped to the zoom limits.
pub fn zoom_percent_for_view(duration_secs: f64, view: View) -> f64 {
    if duration_secs <= 0.0 || view.span() <= 0.0 {
        return 100.0;
    }
    (duration_secs / view.span() * 100.0).clamp(MIN_ZOOM, MAX_ZOOM)
}

/// The next zoom rung above `percent`, capped at 800%.
pub fn next_zoom_step(percent: f64) -> f64 {
    ZOOM_STEPS
        .iter()
        .copied()
        .find(|step| *step > percent + 1e-9)
        .unwrap_or(MAX_ZOOM)
}

/// The next zoom rung below `percent`, floored at 25%.
pub fn previous_zoom_step(percent: f64) -> f64 {
    ZOOM_STEPS
        .iter()
        .copied()
        .rev()
        .find(|step| *step < percent - 1e-9)
        .unwrap_or(MIN_ZOOM)
}

/// Keep a window inside the take; a full-width-at-rest window is the whole take.
fn clamp_view(view: View, duration_secs: f64) -> View {
    let duration = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        0.0
    };
    if duration <= 0.0 || view.span() <= 0.0 {
        return View::full(duration);
    }
    if view.span() >= duration {
        return view;
    }
    let start = view.start_secs.clamp(0.0, duration - view.span());
    View {
        start_secs: start,
        end_secs: start + view.span(),
    }
}

/// The frame at `secs`, clamped to the take.
pub fn frame_at_time(secs: f64, sample_rate: u32, total_frames: usize) -> usize {
    if !secs.is_finite() || secs <= 0.0 || sample_rate == 0 {
        return 0;
    }
    (secs * f64::from(sample_rate))
        .floor()
        .min(total_frames as f64) as usize
}

/// The first and last frame of `view`, rounded outward so no visible sample is dropped.
pub fn visible_frames(view: View, sample_rate: u32, total_frames: usize) -> (usize, usize) {
    if sample_rate == 0 || total_frames == 0 {
        return (0, 0);
    }
    let rate = f64::from(sample_rate);
    let start = (view.start_secs.max(0.0) * rate).floor().max(0.0) as usize;
    let end = (view.end_secs.max(0.0) * rate)
        .ceil()
        .min(total_frames as f64) as usize;
    (start.min(total_frames), end.min(total_frames))
}

/// Where play starts (EDT-21): the playhead, or the selection's in point when the playhead sits
/// outside the selection.
pub fn play_start_frame(position_frames: usize, selection: Option<Selection>) -> usize {
    match selection {
        Some(selection)
            if !selection.is_empty()
                && (position_frames < selection.start || position_frames >= selection.end) =>
        {
            selection.start
        }
        _ => position_frames,
    }
}

/// Whether playback has reached the selection's out point and must stop (EDT-21).
pub fn reached_selection_end(position_frames: usize, selection: Option<Selection>) -> bool {
    selection.is_some_and(|selection| !selection.is_empty() && position_frames >= selection.end)
}

/// The toolbar readout (EDT-10): `Sel 0:08.4 – 0:24.6 (16.2 s)`, with millisecond precision
/// above 200% zoom and tenths at 100%.
pub fn format_selection_readout(start_secs: f64, end_secs: f64, zoom_percent: f64) -> String {
    let decimals = if zoom_percent > 200.0 { 3 } else { 1 };
    let start = format_stamp(start_secs, decimals);
    let end = format_stamp(end_secs, decimals);
    let duration = format_duration((end_secs - start_secs).max(0.0), decimals);
    format!("Sel {start} – {end} ({duration} s)")
}

/// The readout's duration: plain seconds, never a clock, e.g. `16.2` or `16.200`.
fn format_duration(secs: f64, decimals: usize) -> String {
    let scale = if decimals >= 3 { 1000_u64 } else { 10_u64 };
    let units = if secs.is_finite() && secs > 0.0 {
        (secs * scale as f64).floor() as u64
    } else {
        0
    };
    let whole = units / scale;
    let fraction = units % scale;
    if scale == 1000 {
        format!("{whole}.{fraction:03}")
    } else {
        format!("{whole}.{fraction:01}")
    }
}

/// `M:SS.d` or `M:SS.mmm`, truncating so a readout never runs ahead of the audio.
fn format_stamp(secs: f64, decimals: usize) -> String {
    let scale = if decimals >= 3 { 1000_u64 } else { 10_u64 };
    let units = if secs.is_finite() && secs > 0.0 {
        (secs * scale as f64).floor() as u64
    } else {
        0
    };
    let minutes = units / (60 * scale);
    let seconds = (units / scale) % 60;
    let fraction = units % scale;
    if scale == 1000 {
        format!("{minutes}:{seconds:02}.{fraction:03}")
    } else {
        format!("{minutes}:{seconds:02}.{fraction:01}")
    }
}

/// Downmix interleaved samples to mono for the peak pyramid. Mono is borrowed, never cloned.
fn mono_samples(wav: &Wav) -> Cow<'_, [f32]> {
    let channels = usize::from(wav.channels);
    if channels <= 1 {
        return Cow::Borrowed(&wav.samples);
    }
    Cow::Owned(
        wav.samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect(),
    )
}

/// One ruler tick: the time it marks, the pixel it sits at and its label.
#[derive(Clone, Debug, PartialEq)]
pub struct Tick {
    pub secs: f64,
    pub x: f32,
    pub label: String,
}

/// Candidate steps, in seconds, from a tenth of a second to five minutes.
const STEPS: &[f64] = &[
    0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0,
];

/// Choose the smallest step whose labels are at least [`MIN_TICK_SPACING`] apart.
fn ruler_step(duration_secs: f64, width: f32) -> f64 {
    if !(duration_secs.is_finite() && duration_secs > 0.0) || !(width.is_finite() && width > 0.0) {
        return STEPS[0];
    }
    let pixels_per_sec = width as f64 / duration_secs;
    for &step in STEPS {
        if step * pixels_per_sec >= f64::from(MIN_TICK_SPACING) {
            return step;
        }
    }
    *STEPS.last().expect("the ladder is never empty")
}

/// The ruler ticks for a take of `duration_secs` drawn across `width` points.
///
/// Always includes time 0 and never draws a tick past the take. Times are computed as
/// `index * step` so the labels do not drift.
pub fn ruler_ticks(duration_secs: f64, width: f32) -> Vec<Tick> {
    ruler_ticks_view(0.0, duration_secs, width)
}

/// The ruler ticks inside `start_secs..end_secs`, mapped across `width`.
///
/// Ticks stay on whole `step` boundaries of the take, so they do not drift when the view is
/// zoomed or anchored, and none is drawn outside the take.
pub fn ruler_ticks_view(start_secs: f64, end_secs: f64, width: f32) -> Vec<Tick> {
    let span = (end_secs - start_secs).max(0.0);
    let step = ruler_step(span, width);
    let mut ticks = Vec::new();
    if span <= 0.0 || !(width.is_finite() && width > 0.0) {
        ticks.push(Tick {
            secs: start_secs.max(0.0),
            x: 0.0,
            label: format_ruler(start_secs.max(0.0), step),
        });
        return ticks;
    }

    let timeline = Timeline::new(span, width);
    let first = (start_secs.max(0.0) / step - 1e-9).ceil().max(0.0) as i64;
    let last = (end_secs / step + 1e-9).floor() as i64;
    for index in first..=last {
        let secs = index as f64 * step;
        if secs < 0.0 || secs > end_secs + 1e-9 {
            continue;
        }
        ticks.push(Tick {
            secs,
            x: timeline.time_to_x(secs - start_secs),
            label: format_ruler(secs, step),
        });
    }
    ticks
}

/// A ruler label: `M:SS` at one second or coarser, `M:SS.d` below that.
fn format_ruler(secs: f64, step: f64) -> String {
    let tenths = seconds_to_tenths(secs);
    let minutes = tenths / 600;
    let seconds = (tenths / 10) % 60;
    if step >= 1.0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}.{}", tenths % 10)
    }
}

/// The waveform's rectangles for `peaks` across `width` × `height` points, one bar per pixel
/// column, centred on the zero line. Silent columns produce no rectangle.
pub fn waveform_rects(peaks: &Peaks, width: f32, height: f32) -> Vec<[f32; 4]> {
    waveform_rects_range(peaks, 0, peaks.frames(), width, height)
}

/// The waveform's rectangles for the frames covering `view` across the lane.
///
/// Columns cover only the part of the take inside the view and each bar sits at the same
/// time-to-x position the ruler uses, so a zoomed-out lane shows the take in its real portion
/// with blank space around it, not stretched across the whole lane.
pub fn waveform_rects_view(peaks: &Peaks, view: View, width: f32, height: f32) -> Vec<[f32; 4]> {
    if !(width.is_finite() && width > 0.0) || !(height.is_finite() && height > 0.0) {
        return Vec::new();
    }
    let (start, end) = visible_frames(view, peaks.sample_rate(), peaks.frames());
    if start >= end {
        return Vec::new();
    }
    let rate = f64::from(peaks.sample_rate());
    let x0 = view.time_to_x(start as f64 / rate, width);
    let x1 = view.time_to_x(end as f64 / rate, width);
    if x1 <= x0 {
        return Vec::new();
    }
    let columns = ((x1 - x0).round().max(1.0)) as usize;
    let data = peaks.columns(start, end, columns);
    let span = end - start;

    data.iter()
        .enumerate()
        .map(|(index, &(min, max))| {
            let next = span as f64 * index as f64 / columns as f64;
            let c0 = start + next.floor() as usize;
            let next = span as f64 * (index + 1) as f64 / columns as f64;
            let c1 = start + next.floor() as usize;
            let left = view.time_to_x(c0 as f64 / rate, width);
            let right = view.time_to_x(c1.max(c0 + 1) as f64 / rate, width);
            let (top, bottom) = vertical_span(height, WAVE_PAD, min, max);
            [left, top, (right - left).max(1.0), (bottom - top).max(0.0)]
        })
        .collect()
}

/// The waveform's rectangles for `start_frame..end_frame`.
fn waveform_rects_range(
    peaks: &Peaks,
    start_frame: usize,
    end_frame: usize,
    width: f32,
    height: f32,
) -> Vec<[f32; 4]> {
    if !(width.is_finite() && width > 0.0) || !(height.is_finite() && height > 0.0) {
        return Vec::new();
    }
    let columns = width.floor().max(1.0) as usize;
    let data = peaks.columns(start_frame, end_frame, columns);
    // Integer left edges and 1 pt bars keep every column on a device-pixel boundary, so the
    // ink has no antialiased seams at the joins.
    data.iter()
        .enumerate()
        .map(|(index, &(min, max))| {
            let (top, bottom) = vertical_span(height, WAVE_PAD, min, max);
            [index as f32, top, 1.0, (bottom - top).max(0.0)]
        })
        .collect()
}

/// Map min/max pairs to `[x, y, w, h]` rectangles across `width`.
///
/// `x` and `w` are `width / pairs.len()`; the vertical span runs from `max` to `min` around the
/// zero line with [`WAVE_PAD`] clear at the top and bottom. Values are clamped to `-1..=1`, and
/// a pair with no height (silence) yields a zero-height rect the painter skips.
pub fn column_rects(pairs: &[(f32, f32)], width: f32, height: f32, pad: f32) -> Vec<[f32; 4]> {
    if pairs.is_empty() || !(width.is_finite() && width > 0.0) {
        return Vec::new();
    }
    let height = if height.is_finite() && height > 0.0 {
        height
    } else {
        return Vec::new();
    };
    let column_width = width / pairs.len() as f32;

    pairs
        .iter()
        .enumerate()
        .map(|(index, &(min, max))| {
            let (top, bottom) = vertical_span(height, pad, min, max);
            [
                index as f32 * column_width,
                top,
                column_width.max(1.0),
                (bottom - top).max(0.0),
            ]
        })
        .collect()
}

/// The top and bottom of one column's min/max bar, clamped to full scale and inset by `pad`.
fn vertical_span(height: f32, pad: f32, min: f32, max: f32) -> (f32, f32) {
    let half = (height * 0.5 - pad.max(0.0)).max(0.0);
    let center = height * 0.5;
    let low = min.clamp(-1.0, 1.0);
    let high = max.clamp(-1.0, 1.0);
    (center - high * half, center - low * half)
}

fn waveform_shape(
    peaks: &Peaks,
    view: View,
    width: f32,
    height: f32,
    ink: Color,
    zero: Color,
) -> Shape {
    let mut shape = Shape::new();
    if height.is_finite() && height > 0.0 {
        shape = shape.rect([0.0, height * 0.5 - 0.5, width, 1.0], zero);
    }
    for rect in waveform_rects_view(peaks, view, width, height) {
        if rect[3] > 0.0 {
            shape = shape.rect(rect, ink);
        }
    }
    shape
}

/// The playhead's left edge in points: the transport position through the timeline, clamped so
/// the 1 px line stays inside `0..width - 1`.
pub fn playhead_x(position_frames: usize, sample_rate: u32, duration_secs: f64, width: f32) -> f32 {
    playhead_x_in_view(
        position_frames,
        sample_rate,
        View::full(duration_secs),
        width,
    )
}

/// The playhead's left edge inside the visible window, clamped to `0..width - 1`.
pub fn playhead_x_in_view(position_frames: usize, sample_rate: u32, view: View, width: f32) -> f32 {
    if !(width.is_finite() && width > 0.0) || sample_rate == 0 {
        return 0.0;
    }
    let secs = position_frames as f64 / f64::from(sample_rate);
    view.time_to_x(secs, width)
        .clamp(0.0, (width - 1.0).max(0.0))
}

/// The playhead triangle's left edge: centred on the line, but kept fully inside the lane.
pub fn playhead_triangle_x(playhead_x: f32, width: f32) -> f32 {
    if !(width.is_finite() && width > 0.0) {
        return 0.0;
    }
    (playhead_x - 5.5).clamp(0.0, (width - 11.0).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_triangle_stays_inside_the_lane_at_both_edges() {
        assert_eq!(playhead_triangle_x(0.0, 1000.0), 0.0);
        assert_eq!(playhead_triangle_x(500.0, 1000.0), 494.5);
        assert_eq!(playhead_triangle_x(999.0, 1000.0), 989.0);
        assert_eq!(playhead_triangle_x(0.0, 0.0), 0.0);
    }

    #[test]
    fn ruler_step_grows_until_labels_are_far_enough_apart() {
        assert_eq!(ruler_step(2.0, 1000.0), 0.2);
        assert_eq!(ruler_step(10.0, 1000.0), 1.0);
        assert_eq!(ruler_step(60.0, 1200.0), 5.0);
        assert_eq!(ruler_step(0.0, 1000.0), 0.1);
        assert_eq!(ruler_step(1.0, 0.0), 0.1);
    }

    #[test]
    fn ruler_labels_start_at_zero_and_never_pass_the_take() {
        let ticks = ruler_ticks(2.0, 1000.0);
        assert_eq!(ticks.len(), 11);
        assert_eq!(ticks[0].label, "0:00.0");
        assert_eq!(ticks[0].x, 0.0);
        assert_eq!(ticks[1].label, "0:00.2");
        assert!((ticks[1].x - 100.0).abs() < 1e-3);
        let last = ticks.last().expect("ticks");
        assert_eq!(last.label, "0:02.0");
        assert!((last.x - 1000.0).abs() < 1e-3);
    }

    #[test]
    fn ruler_labels_switch_to_whole_seconds_at_one_second() {
        let ticks = ruler_ticks(10.0, 1000.0);
        assert_eq!(ticks[0].label, "0:00");
        assert_eq!(ticks[1].label, "0:01");
        assert_eq!(ticks.last().expect("ticks").label, "0:10");
    }

    #[test]
    fn every_ruler_tick_stays_inside_the_timeline() {
        for (duration, width) in [(2.0, 1000.0), (60.0, 1200.0), (0.3, 320.0)] {
            for tick in ruler_ticks(duration, width) {
                assert!(tick.x >= 0.0 && tick.x <= width, "tick at {}", tick.x);
                assert!(tick.secs <= duration + 1e-9);
            }
        }
    }

    #[test]
    fn waveform_columns_map_to_expected_rects() {
        // 512 samples: two base buckets of 256 frames.
        let mut samples = vec![0.0f32; 512];
        samples[0] = -0.5;
        samples[255] = 0.25;
        samples[256] = -0.75;
        samples[511] = 0.5;
        let peaks = Peaks::build(&samples, 48_000);

        let rects = waveform_rects(&peaks, 100.0, 100.0);
        assert_eq!(rects.len(), 100, "one bar per pixel column");

        // Re-map the two buckets directly for an exact coordinate check.
        let pairs = peaks.columns(0, peaks.frames(), 2);
        assert_eq!(pairs, vec![(-0.5, 0.25), (-0.75, 0.5)]);
        let rects = column_rects(&pairs, 100.0, 100.0, 8.0);
        assert_eq!(rects.len(), 2);

        // half = 100/2 - 8 = 42; centre = 50.
        assert_rect(rects[0], [0.0, 50.0 - 0.25 * 42.0, 50.0, 0.75 * 42.0]);
        assert_rect(rects[1], [50.0, 50.0 - 0.5 * 42.0, 50.0, 1.25 * 42.0]);
    }

    #[test]
    fn silence_and_out_of_range_samples_clamp_safely() {
        let rects = column_rects(&[(0.0, 0.0), (-2.0, 2.0)], 100.0, 230.0, 8.0);
        assert_eq!(rects[0][3], 0.0, "silence has no height");
        assert_rect(rects[1], [50.0, 8.0, 50.0, 214.0]);
        assert_eq!(column_rects(&[], 100.0, 100.0, 8.0).len(), 0);
        assert_eq!(column_rects(&[(0.0, 1.0)], 0.0, 100.0, 8.0).len(), 0);
    }

    #[test]
    fn playhead_maps_position_and_clamps_at_both_edges() {
        let duration = 10.0;
        let width = 1000.0;
        assert_eq!(playhead_x(0, 48_000, duration, width), 0.0);
        assert!((playhead_x(240_000, 48_000, duration, width) - 500.0).abs() < 1e-3);
        assert_eq!(
            playhead_x(480_000, 48_000, duration, width),
            999.0,
            "the line's left edge stops one pixel before the right edge"
        );
        assert_eq!(
            playhead_x(9_600_000, 48_000, duration, width),
            999.0,
            "a position past the take clamps"
        );
        assert_eq!(playhead_x(0, 0, duration, width), 0.0, "no rate, no x");
        assert_eq!(playhead_x(0, 48_000, 0.0, 0.0), 0.0);
    }

    fn assert_rect(actual: [f32; 4], expected: [f32; 4]) {
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!((a - e).abs() < 1e-3, "rect {actual:?} != {expected:?}");
        }
    }

    #[test]
    fn mono_downmix_averages_channels() {
        let stereo = Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: vec![1.0, 0.0, -1.0, 0.0],
        };
        assert_eq!(mono_samples(&stereo).as_ref(), [0.5, -0.5]);
    }

    #[test]
    fn transport_advances_the_playhead_and_stops_at_the_end() {
        use aura_io::{WavFormat, write_wav};

        let path =
            std::env::temp_dir().join(format!("aura-ui-edit-transport-{}.wav", std::process::id()));
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.25; 48_000],
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the test take");

        let mut state = State::open(&path, true);
        assert_eq!(state.sample_rate, 48_000, "the real take's rate");
        assert_eq!(state.name, path.file_name().unwrap().to_string_lossy());
        assert!(state.peaks().is_some());
        assert_eq!(state.position_frames(), 0);

        state.toggle();
        assert!(state.is_playing());
        state.advance(0.5);
        assert_eq!(state.position_frames(), 24_000, "half a second at 48 kHz");

        state.advance(9.5);
        assert_eq!(state.position_frames(), 48_000, "clamped to the take");
        assert!(!state.is_playing(), "reaching the end stops playback");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_window_state_opens_no_device_before_play() {
        use aura_io::{WavFormat, write_wav};

        let path =
            std::env::temp_dir().join(format!("aura-ui-edit-no-device-{}.wav", std::process::id()));
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.1; 4_800],
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the test take");

        let state = State::open(&path, false);
        let Ok(loaded) = &state.loaded else {
            panic!("the take must load");
        };
        assert!(
            matches!(loaded.playback, Playback::Silent(_)),
            "a window keeps the silent player until the first Play"
        );
        assert!(state.device_error().is_none());
        assert!(!state.is_playing());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_take_keeps_the_real_error() {
        let path = std::env::temp_dir().join("aura-ui-edit-missing-take.wav");
        let _ = std::fs::remove_file(&path);
        let state = State::open(&path, true);
        let message = match &state.loaded {
            Err(message) => message,
            Ok(_) => panic!("a missing file must not load"),
        };
        assert!(!message.is_empty(), "the real message is kept");
        assert_eq!(state.duration_secs, 0.0);
    }

    #[test]
    fn selection_normalizes_right_to_left_and_clamps_to_the_take() {
        let right_to_left = Selection::new(700, 300, 1_000);
        assert_eq!(
            right_to_left,
            Selection {
                start: 300,
                end: 700
            }
        );
        assert_eq!(right_to_left.len(), 400);

        let past_the_end = Selection::new(1_200, 900, 1_000);
        assert_eq!(
            past_the_end,
            Selection {
                start: 900,
                end: 1_000
            }
        );

        let both_past = Selection::new(2_000, 300, 1_000);
        assert_eq!(
            both_past,
            Selection {
                start: 300,
                end: 1_000
            }
        );
        assert_eq!(Selection::new(10, 10, 1_000).len(), 0);
    }

    #[test]
    fn play_start_uses_the_in_point_only_when_the_playhead_is_outside() {
        let selection = Some(Selection {
            start: 100,
            end: 400,
        });
        assert_eq!(
            play_start_frame(200, selection),
            200,
            "inside keeps the playhead"
        );
        assert_eq!(
            play_start_frame(100, selection),
            100,
            "at the in point stays"
        );
        assert_eq!(
            play_start_frame(50, selection),
            100,
            "before the range starts at in"
        );
        assert_eq!(
            play_start_frame(400, selection),
            100,
            "the out point is outside"
        );
        assert_eq!(
            play_start_frame(900, selection),
            100,
            "after the range starts at in"
        );
        assert_eq!(
            play_start_frame(50, None),
            50,
            "no selection keeps the playhead"
        );
    }

    #[test]
    fn playback_reaches_and_stops_at_the_out_point() {
        let selection = Some(Selection {
            start: 100,
            end: 400,
        });
        assert!(!reached_selection_end(399, selection));
        assert!(reached_selection_end(400, selection));
        assert!(reached_selection_end(500, selection));
        assert!(!reached_selection_end(400, None));
        assert!(!reached_selection_end(
            400,
            Some(Selection { start: 4, end: 4 })
        ));
    }

    #[test]
    fn zoom_steps_walk_the_ladder_without_overflow() {
        assert_eq!(next_zoom_step(25.0), 50.0);
        assert_eq!(next_zoom_step(100.0), 200.0);
        assert_eq!(next_zoom_step(800.0), 800.0, "the top end stops at 800");
        assert_eq!(previous_zoom_step(800.0), 400.0);
        assert_eq!(previous_zoom_step(100.0), 50.0);
        assert_eq!(previous_zoom_step(25.0), 25.0, "the bottom end stops at 25");

        let mut percent = 25.0;
        for expected in [50.0, 100.0, 200.0, 400.0, 800.0] {
            percent = next_zoom_step(percent);
            assert_eq!(percent, expected);
        }
        for expected in [400.0, 200.0, 100.0, 50.0, 25.0] {
            percent = previous_zoom_step(percent);
            assert_eq!(percent, expected);
        }
    }

    #[test]
    fn anchored_zoom_keeps_the_anchor_time_under_the_same_x() {
        let width = 1_000.0;
        let duration = 30.0;
        let anchor = 12.0;
        let base = View::full(duration);
        let anchor_x = base.time_to_x(anchor, width);
        assert!((anchor_x - 400.0).abs() < 1e-3);

        let mut view = base;
        for percent in [200.0, 400.0, 800.0] {
            view = zoom_view(duration, percent, anchor, view.fraction(anchor));
            let x = view.time_to_x(anchor, width);
            assert!(
                (x - anchor_x).abs() < 1e-3,
                "at {percent}% the anchor moved to {x}"
            );
        }
    }

    #[test]
    fn visible_range_math_follows_zoom_and_stays_on_the_take() {
        let duration = 30.0;
        assert_eq!(View::full(duration).span(), 30.0);

        let fit = zoom_view(duration, 100.0, 15.0, 0.5);
        assert!((fit.start_secs - 0.0).abs() < 1e-9);
        assert!((fit.end_secs - 30.0).abs() < 1e-9);

        let double = zoom_view(duration, 200.0, 15.0, 0.5);
        assert!((double.span() - 15.0).abs() < 1e-9);
        assert!((double.start_secs - 7.5).abs() < 1e-9);

        let octuple = zoom_view(duration, 800.0, 15.0, 0.5);
        assert!((octuple.span() - 3.75).abs() < 1e-9);

        let wide = zoom_view(duration, 50.0, 15.0, 0.5);
        assert!((wide.span() - 60.0).abs() < 1e-9);
        assert!(
            (wide.start_secs + 15.0).abs() < 1e-9,
            "the take stays centred"
        );

        assert_eq!(
            visible_frames(
                View {
                    start_secs: 5.0,
                    end_secs: 10.0
                },
                1_000,
                30_000
            ),
            (5_000, 10_000)
        );
        assert_eq!(
            visible_frames(
                View {
                    start_secs: -5.0,
                    end_secs: 40.0
                },
                1_000,
                30_000
            ),
            (0, 30_000)
        );
    }

    #[test]
    fn the_readout_precision_follows_zoom() {
        assert_eq!(
            format_selection_readout(8.4, 24.6, 100.0),
            "Sel 0:08.4 – 0:24.6 (16.2 s)"
        );
        assert_eq!(
            format_selection_readout(8.4, 24.6, 200.0),
            "Sel 0:08.4 – 0:24.6 (16.2 s)",
            "200% is still tenths"
        );
        assert_eq!(
            format_selection_readout(8.4, 24.6, 400.0),
            "Sel 0:08.400 – 0:24.600 (16.200 s)"
        );
    }

    #[test]
    fn play_within_a_selection_starts_at_in_and_stops_at_out() {
        use aura_io::{WavFormat, write_wav};

        let path = std::env::temp_dir().join(format!(
            "aura-ui-edit-selection-play-{}.wav",
            std::process::id()
        ));
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.1; 48_000],
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the test take");

        let mut state = State::open(&path, true);
        state.selection = Some(Selection::new(12_000, 24_000, 48_000));
        state.seek_frames(0);
        state.toggle();
        assert_eq!(
            state.position_frames(),
            12_000,
            "playback starts at the in point"
        );
        state.advance(2.0);
        assert_eq!(
            state.position_frames(),
            24_000,
            "playback stops at the out point"
        );
        assert!(!state.is_playing());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn waveform_aligns_with_the_ruler_when_zoomed_out() {
        let width = 1_000.0;
        let duration = 30.0;
        let peaks = Peaks::build(&vec![0.5_f32; 240_000], 8_000);
        let view = zoom_view(duration, 50.0, 15.0, 0.5);
        assert!(view.start_secs < 0.0, "half zoom shows blank space");

        let rects = waveform_rects_view(&peaks, view, width, 100.0);
        assert!(!rects.is_empty());
        let first = rects.first().expect("first bar");
        let last = rects.last().expect("last bar");
        let take_left = view.time_to_x(0.0, width);
        let take_right = view.time_to_x(duration, width);
        assert!((take_left - 250.0).abs() < 1e-3, "take starts at 25%");
        assert!((first[0] - take_left).abs() < 1e-3);
        assert!(
            (last[0] + last[2] - take_right).abs() < 1.0,
            "the waveform ends where the ruler ends"
        );

        let ticks = ruler_ticks_view(view.start_secs, view.end_secs, width);
        let zero = ticks.iter().find(|tick| tick.secs == 0.0).expect("tick 0");
        let end = ticks
            .iter()
            .find(|tick| tick.secs == duration)
            .expect("tick 30");
        assert!(
            (zero.x - first[0]).abs() < 1e-3,
            "0 aligns with the first bar"
        );
        assert!(
            (end.x - (last[0] + last[2])).abs() < 1.0,
            "30 s aligns with the last bar"
        );
    }

    #[test]
    fn zoom_back_from_selection_to_100_percent_is_exactly_fit() {
        use aura_io::{WavFormat, write_wav};

        let path =
            std::env::temp_dir().join(format!("aura-ui-edit-zoom-fit-{}.wav", std::process::id()));
        let wav = Wav {
            sample_rate: 8_000,
            channels: 1,
            samples: vec![0.2; 8_000 * 30],
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the test take");

        let mut state = State::open(&path, true);
        state.set_scene_selection();
        state.zoom_to_selection();
        assert!(state.zoom_percent > 100.0);
        assert!(state.view.span() < state.duration_secs);

        while state.zoom_percent > 100.0 + 1e-9 {
            state.zoom_step(false);
        }
        assert_eq!(state.zoom_percent, 100.0);
        assert_eq!(
            state.view,
            View::full(state.duration_secs),
            "100% is exactly the whole take, with no blank space"
        );

        let _ = std::fs::remove_file(&path);
    }

    // --- S7c: edit actions, clip gain, undo/redo (EDT-12/14/19/26/28) --------------------

    /// Write a mono test take and open it as a headless Edit screen.
    fn edit_state(samples: Vec<f32>, rate: u32, label: &str) -> (State, PathBuf) {
        use aura_io::{WavFormat, write_wav};

        let path =
            std::env::temp_dir().join(format!("aura-ui-s7c-{label}-{}.wav", std::process::id()));
        let wav = Wav {
            sample_rate: rate,
            channels: 1,
            samples,
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the test take");
        (State::open(&path, true), path)
    }

    /// The project's current render, for exact before/after comparisons.
    fn rendered_samples(state: &State) -> Vec<f32> {
        state
            .loaded
            .as_ref()
            .expect("the take loads")
            .project
            .render()
            .samples
    }

    #[test]
    fn edit_action_enabling_needs_a_take_and_a_selection() {
        let selection = Some(Selection { start: 10, end: 20 });
        let empty_selection = Some(Selection { start: 10, end: 10 });

        for action in [EditAction::Trim, EditAction::Delete, EditAction::Silence] {
            assert!(action.needs_selection());
            assert!(!action.enabled(false, selection), "{action:?} needs a take");
            assert!(!action.enabled(true, None), "{action:?} needs a selection");
            assert!(
                !action.enabled(true, empty_selection),
                "an empty selection is no selection"
            );
            assert!(action.enabled(true, selection));
        }

        for action in [
            EditAction::FadeIn,
            EditAction::FadeOut,
            EditAction::Normalize,
        ] {
            assert!(!action.needs_selection());
            assert!(action.enabled(true, None), "works on the whole take");
            assert!(action.enabled(true, selection));
            assert!(!action.enabled(false, None));
        }
    }

    #[test]
    fn trim_edits_keep_exactly_the_selected_frames() {
        let source: Vec<f32> = (0..100).map(|index| index as f32 / 100.0).collect();

        let render = |start: usize, end: usize| {
            let mut project = Project::new(Wav {
                sample_rate: 48_000,
                channels: 1,
                samples: source.clone(),
            });
            let edits = trim_edits(start, end, 100);
            for edit in &edits {
                project.push(*edit);
            }
            (edits.len(), project.render().samples)
        };

        let (edits, kept) = render(20, 60);
        assert_eq!(edits, 2, "head and tail are two ripple deletes");
        assert_eq!(kept, source[20..60]);

        let (edits, kept) = render(0, 40);
        assert_eq!(edits, 1, "a selection at the start only deletes the tail");
        assert_eq!(kept, source[0..40]);

        let (edits, kept) = render(60, 100);
        assert_eq!(edits, 1, "a selection at the end only deletes the head");
        assert_eq!(kept, source[60..]);

        assert!(
            trim_edits(0, 100, 100).is_empty(),
            "the whole take is a no-op"
        );
        assert!(
            trim_edits(40, 20, 100).is_empty(),
            "an inverted range is a no-op"
        );
    }

    #[test]
    fn trim_clears_selection_resets_playhead_and_refits() {
        let (mut state, path) = edit_state(vec![0.2; 8_000 * 30], 8_000, "trim");
        state.set_scene_selection();
        let before_version = state.take_version;
        let before = rendered_samples(&state);

        let message = state.trim().expect("a selection trims");
        assert_eq!(message, "Trimmed 16.2 s");

        assert!(state.selection.is_none(), "EDT-12 clears the selection");
        assert_eq!(state.position_frames(), 0, "EDT-12 moves the playhead to 0");
        assert_eq!(state.zoom_percent, 100.0);
        assert_eq!(state.view, View::full(state.duration_secs));
        assert!((state.duration_secs - 16.2).abs() < 1e-9);
        assert_eq!(state.take_frames(), (16.2 * 8_000.0) as usize);
        assert!(state.take_version > before_version, "the take changed");
        assert!(state.can_undo());
        let trimmed = rendered_samples(&state);

        assert!(state.undo_step());
        assert!((state.duration_secs - 30.0).abs() < 1e-9);
        assert_eq!(state.take_frames(), 8_000 * 30);
        assert_eq!(
            rendered_samples(&state),
            before,
            "undo restores the samples"
        );

        assert!(state.redo_step());
        assert_eq!(rendered_samples(&state), trimmed, "redo restores the trim");
        assert!((state.duration_secs - 16.2).abs() < 1e-9);
        assert!(!state.can_redo());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn delete_ripples_and_silence_keeps_time() {
        let (mut state, path) = edit_state(vec![0.25; 8_000 * 2], 8_000, "delete-silence");
        let total = state.take_frames();
        let original = rendered_samples(&state);

        assert!(
            state.apply_action(EditAction::Delete).is_none(),
            "Delete needs a selection"
        );
        assert!(
            state.apply_action(EditAction::Silence).is_none(),
            "Silence needs a selection"
        );

        state.selection = Some(Selection::new(4_000, 8_000, total));
        let message = state.apply_action(EditAction::Delete).expect("delete runs");
        assert_eq!(message, "Deleted 0.5 s");
        assert_eq!(state.take_frames(), total - 4_000, "Delete removes time");
        assert!(state.selection.is_none());

        assert!(state.undo_step());
        assert_eq!(state.take_frames(), total);
        assert_eq!(rendered_samples(&state), original, "delete undo is exact");

        state.selection = Some(Selection::new(4_000, 8_000, total));
        let message = state
            .apply_action(EditAction::Silence)
            .expect("silence runs");
        assert_eq!(message, "Silenced 0.5 s");
        assert_eq!(state.take_frames(), total, "Silence keeps time");
        assert_eq!(
            state.selection,
            Some(Selection::new(4_000, 8_000, total)),
            "Silence keeps the selection (EDT-26)"
        );
        let samples = rendered_samples(&state);
        assert!(samples[4_000..8_000].iter().all(|sample| *sample == 0.0));
        assert!(samples[..4_000].iter().any(|sample| *sample != 0.0));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clip_gain_clamps_rounds_and_nudges() {
        assert_eq!(clamp_gain_db(20.0), GAIN_MAX_DB);
        assert_eq!(clamp_gain_db(-30.0), GAIN_MIN_DB);
        assert_eq!(clamp_gain_db(3.14159), 3.1);
        assert_eq!(clamp_gain_db(f32::NAN), 0.0);
        assert_eq!(clamp_gain_db(f32::INFINITY), 0.0);

        assert_eq!(nudge_gain_db(0.0, 1.0), 0.5);
        assert_eq!(nudge_gain_db(0.0, -1.0), -0.5);
        assert_eq!(nudge_gain_db(11.8, 1.0), 12.0, "the top clamps");
        assert_eq!(nudge_gain_db(-23.8, -1.0), -24.0, "the floor clamps");

        assert_eq!(format_gain_db(0.0), "0.0 dB");
        assert_eq!(format_gain_db(3.0), "+3.0 dB");
        assert_eq!(format_gain_db(-6.5), "-6.5 dB");

        assert_eq!(gain_fraction(GAIN_MIN_DB), 0.0);
        assert_eq!(gain_fraction(GAIN_MAX_DB), 1.0);
        assert_eq!(gain_from_fraction(0.0), GAIN_MIN_DB);
        assert_eq!(gain_from_fraction(1.0), GAIN_MAX_DB);
        assert_eq!(gain_from_fraction(0.5), -6.0, "the middle is −6 dB");
    }

    #[test]
    fn clip_gain_applies_over_selection_or_take_and_undoes_exactly() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 2], 8_000, "clip-gain");
        let total = state.take_frames();
        let original = rendered_samples(&state);

        state.gain_db = 6.0;
        let message = state.commit_gain().expect("gain commits");
        assert_eq!(message, "Clip gain +6.0 dB");
        assert_eq!(state.gain_db, 6.0);
        let gained = rendered_samples(&state);
        let peak = gained
            .iter()
            .fold(0.0_f32, |max, sample| max.max(sample.abs()));
        assert!(
            (peak - 0.2).abs() < 0.01,
            "6 dB is about double, got {peak}"
        );

        assert!(state.undo_step());
        assert_eq!(rendered_samples(&state), original, "gain undo is exact");
        assert_eq!(state.gain_db, 0.0, "the whole-take readout returns to 0");
        assert!(state.redo_step());
        assert_eq!(rendered_samples(&state), gained, "gain redo is exact");
        assert_eq!(state.gain_db, 6.0);
        assert!(state.undo_step());

        // A selection scopes the same edit, and the readout follows the range.
        state.selection = Some(Selection::new(0, 4_000, total));
        state.sync_gain_readout();
        assert_eq!(state.gain_db, 0.0, "this range has no gain yet");
        state.gain_db = -6.0;
        state
            .commit_gain()
            .expect("gain commits over the selection");
        assert_eq!(state.gain_db, -6.0, "the readout is the scoped gain");
        let scoped = rendered_samples(&state);
        assert!(scoped[..4_000].iter().all(|sample| sample.abs() < 0.06));
        assert!(scoped[4_000..].iter().all(|sample| sample.abs() > 0.09));

        state.clear_selection();
        assert_eq!(
            state.gain_db, 0.0,
            "the whole-take readout ignores a scoped gain"
        );
        assert!(state.undo_step());
        assert_eq!(rendered_samples(&state), original, "scoped undo is exact");
        assert!(state.redo_step());
        assert_eq!(rendered_samples(&state), scoped, "scoped redo is exact");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn undo_and_redo_restore_the_rendered_samples_exactly() {
        let samples: Vec<f32> = (0..8_000 * 2)
            .map(|index| (index as f32 * 0.01).sin() * 0.4)
            .collect();
        let (mut state, path) = edit_state(samples, 8_000, "undo-exact");
        let before = rendered_samples(&state);

        state.selection = Some(Selection::new(2_000, 6_000, state.take_frames()));
        state.apply_action(EditAction::FadeIn).expect("fade runs");
        state.selection = None;
        state
            .apply_action(EditAction::Normalize)
            .expect("normalize runs");
        let after = rendered_samples(&state);
        assert_ne!(before, after, "the edits changed the audio");

        assert!(state.undo_step());
        assert!(state.undo_step());
        assert_eq!(rendered_samples(&state), before, "undo is exact");

        assert!(state.redo_step());
        assert!(state.redo_step());
        assert_eq!(rendered_samples(&state), after, "redo is exact");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn deleting_everything_leaves_an_empty_take() {
        let (mut state, path) = edit_state(vec![0.3; 8_000], 8_000, "delete-all");
        let total = state.take_frames();
        let original = rendered_samples(&state);
        state.selection = Some(Selection::new(0, total, total));

        let message = state.apply_action(EditAction::Delete).expect("delete runs");
        assert_eq!(message, "Deleted 1.0 s");
        assert_eq!(state.take_frames(), 0);
        assert_eq!(state.duration_secs, 0.0);
        assert_eq!(state.position_frames(), 0);
        assert!(!state.is_playing());
        assert!(
            waveform_rects_view(state.peaks().expect("peaks"), View::full(0.0), 200.0, 100.0)
                .is_empty(),
            "an empty take draws no waveform"
        );

        assert!(state.undo_step(), "an empty take is still undoable");
        assert_eq!(state.take_frames(), total);
        assert_eq!(
            rendered_samples(&state),
            original,
            "undoing delete-all restores the samples exactly"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_edit_refreshes_the_waveform_from_the_new_take() {
        let (mut state, path) = edit_state(vec![0.5; 8_000], 8_000, "wave-refresh");
        let version = state.take_version;
        state.selection = Some(Selection::new(0, 8_000, 8_000));

        state
            .apply_action(EditAction::Silence)
            .expect("silence runs");

        assert!(state.take_version > version, "the memo key changes");
        assert_eq!(state.take_frames(), 8_000, "silence keeps the length");
        let (min, max) = state
            .peaks()
            .expect("peaks")
            .columns(0, 8_000, 1)
            .into_iter()
            .next()
            .expect("one column");
        assert_eq!((min, max), (0.0, 0.0), "the peaks show silence now");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn trimming_the_whole_take_is_a_no_op() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "whole-trim");
        let total = state.take_frames();
        state.selection = Some(Selection::new(0, total, total));
        let version = state.take_version;
        let before = rendered_samples(&state);

        assert!(state.trim().is_none(), "there is nothing to remove");
        assert_eq!(state.take_version, version, "the take did not change");
        assert_eq!(rendered_samples(&state), before);
        assert_eq!(
            state.selection,
            Some(Selection::new(0, total, total)),
            "the selection stays"
        );
        assert_eq!(state.take_frames(), total);
        assert!(!state.can_undo(), "no undo step was created");
        assert!(!state.undo_step());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn gain_drag_commits_one_step_and_cancels_cleanly() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "gain-drag");
        let before = rendered_samples(&state);
        let version = state.take_version;

        state.begin_gain_drag();
        state.preview_gain(1.0);
        state.preview_gain(0.75);
        assert!(
            state.finish_gain_drag(true).is_none(),
            "a cancelled drag commits nothing"
        );
        assert_eq!(state.gain_db, 0.0, "the start value comes back");
        assert_eq!(state.take_version, version);

        state.begin_gain_drag();
        state.preview_gain(0.75);
        let message = state.finish_gain_drag(false).expect("the drag commits");
        assert_eq!(message, "Clip gain +3.0 dB");
        assert_eq!(
            state.loaded.as_ref().expect("take").project.edits().len(),
            1,
            "one Edit::Gain for the whole gesture"
        );
        let gained = rendered_samples(&state);
        assert_ne!(gained, before);

        assert!(state.undo_step());
        assert_eq!(
            rendered_samples(&state),
            before,
            "one undo reverts the whole drag"
        );
        assert!(state.redo_step());
        assert_eq!(rendered_samples(&state), gained);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_empty_take_keeps_actions_and_transport_safe() {
        let (mut state, path) = edit_state(vec![0.2; 4_000], 8_000, "empty-safe");
        let total = state.take_frames();
        state.selection = Some(Selection::new(0, total, total));
        state
            .apply_action(EditAction::Delete)
            .expect("delete everything");
        assert_eq!(state.take_frames(), 0);

        for action in [
            EditAction::Trim,
            EditAction::FadeIn,
            EditAction::FadeOut,
            EditAction::Normalize,
            EditAction::Delete,
            EditAction::Silence,
        ] {
            assert!(
                state.apply_action(action).is_none(),
                "{action:?} must be disabled on an empty take"
            );
        }
        assert!(state.trim().is_none());
        assert!(state.commit_gain().is_none());

        state.toggle();
        assert!(!state.is_playing(), "an empty take never starts");
        state.advance(1.0);
        state.seek_frames(500);
        assert_eq!(state.position_frames(), 0);
        assert_eq!(state.position_secs(), 0.0);
        assert_eq!(state.selection_readout(), None);

        assert!(state.undo_step());
        assert_eq!(state.take_frames(), total);

        let _ = std::fs::remove_file(&path);
    }
}

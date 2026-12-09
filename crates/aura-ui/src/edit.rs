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
//!
//! Long renders run off the UI thread (D-18): a re-render after any edit and the Cleanup apply
//! and preview each run on a worker while [`poll`] only inspects a shared job and keeps painting.
//! The screen shows `Processing…` / `Applying…` while work is pending (CLN-08, CLN-10, CLN-12).

use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aura_ai::config::BackendSelection;
use aura_ai::download::DownloadError;
use aura_ai::models::ModelDownload;
use aura_audio::{Output, Player, list_output_devices};
use aura_doc::{Edit, Marker, Project, Range, StageCache};
use aura_dsp::resample::{resample_to, scaled_len};
use aura_dsp::{
    CleanupSettings, DEFAULT_HIGH_PASS_HZ, DEFAULT_LEVELER_AMOUNT, DeEssSettings, DeHumSettings,
    FindingKind, Findings, HIGH_PASS_CHOICES_HZ, HumTarget, KEEP_SILENCE_MAX_SECS,
    KEEP_SILENCE_MIN_SECS, LevelerSettings, LoudnessMeasurement, LoudnessTarget,
    MIN_SILENCE_MAX_SECS, MIN_SILENCE_MIN_SECS, PLAYBACK_RATES, SILENCE_THRESHOLD_MAX_DB,
    SILENCE_THRESHOLD_MIN_DB, Severity, SilenceSettings, TONE_MAX_DB, TONE_MIN_DB, ToneSettings,
    analyze, find_removable_silences, measure_loudness, normalize_loudness, suggest,
};
use aura_io::{ExportFormat, ExportReport, Wav, WavFormat, export, read_wav};
use aura_wave::{Peaks, Timeline, snap_zero_crossing_interleaved};
use rune::color::Color;
use rune::{
    Align, Cursor, Cx, El, FileDialogOptions, Key, KeyEvent, Phase, ScrollSpec, Shadow, Shape,
    Side, TextEdit, Tx, canvas, col, el, memo, row, text,
};
use rune_kit::{ScrollBar, ScrollBarStyle};

use crate::autosave::{self, Autosave, SaveState};
use crate::cleanup_dock::{
    BandTint, CleanupSide, DOCK_PAD_X, DOCK_PAD_Y, DockLayout, LiveAudition, PinCluster, StartFrom,
    StrengthReadout, apply_strength, band_cells, coverage_caption, found_detail, found_label,
    found_measure, found_pass, found_summary, found_title, layout_pins, peek_toggle, pin_spots,
    pins_are_dots, severity_fill, severity_word, start_options, strength_knob, strength_readout,
    window_around,
};
use crate::components::{
    ChipTone, SliderSpec, button_icon, button_primary, button_primary_toolbar, button_quiet,
    button_secondary, button_toolbar, button_toolbar_icon, button_with_icon, chip, input_field,
    menu_row, popover, segmented, segmented_compact, segmented_with_disabled, slider, slider_track,
    title_bar_with, toast_action, toggle, toggle_track,
};
use crate::icons::{Glyph, icon, icon_at};
use crate::library;
use crate::theme::{MOTION, Theme, appearance_index, radius, space};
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
/// Wake one autosave debounce window after an edit made inside [`poll`] (MOD-04).
const AUTOSAVE_WAKE: Duration = Duration::from_millis(1_000);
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
/// Maximum search radius when snapping selection edges to a zero crossing (EDT-03).
const ZERO_CROSSING_SNAP_MS: f64 = 5.0;
/// How long the `⌭` zero-crossing snap indicator stays visible beside the readout (EDT-03).
const SNAP_INDICATOR_SECS: f64 = 1.0;
/// How long an edit toast stays up (GLB-02, EDT-12).
const TOAST_SECS: f64 = 6.0;
/// Clip gain's floor, in dB (EDT-19).
pub const GAIN_MIN_DB: f32 = -24.0;
/// Clip gain's ceiling, in dB (EDT-19).
pub const GAIN_MAX_DB: f32 = 12.0;
/// Clip gain's wheel and keyboard nudge, in dB (EDT-19).
pub const GAIN_STEP_DB: f32 = 0.5;
/// Normalize's default peak target, -1.0 dBFS (EDT-14).
const NORMALIZE_TARGET_DB: f32 = -1.0;
/// Normalize's quietest peak target, in dBFS (EDT-14).
pub const NORMALIZE_MIN_DB: f32 = -24.0;
/// Normalize's loudest peak target, in dBFS: full scale (EDT-14).
pub const NORMALIZE_MAX_DB: f32 = 0.0;
/// Normalize's slider step, in dB (EDT-14).
pub const NORMALIZE_STEP_DB: f32 = 0.5;
/// The width of the Markers panel docked beside the lane (EDT-31).
pub const MARKER_PANEL_WIDTH: f32 = 280.0;
/// The docked Fine-tune sheet's width (CLN-21, D-28).
pub const CLEANUP_FINE_WIDTH: f32 = 360.0;
/// The sampled preview's length, in seconds (CLN-08). A selection shorter than this is used whole.
pub const CLEANUP_SAMPLE_SECS: f64 = 7.0;
/// How long the sheet waits after the last control change before rendering the sample (CLN-08).
const CLEANUP_PREVIEW_DEBOUNCE: f64 = 0.03;
/// The divider's hit area, and the round handle drawn inside it (CLN-09).
const CLEANUP_DIVIDER_HIT: f32 = 24.0;
/// Dragging the divider this close to an end snaps it to 0 or 100% (CLN-09).
pub const CLEANUP_DIVIDER_SNAP: f32 = 0.02;
/// Noise removal's floor, in dB (CLN-04).
pub const CLEANUP_NOISE_MIN_DB: f32 = -30.0;
/// Noise removal's ceiling, in dB (CLN-04).
pub const CLEANUP_NOISE_MAX_DB: f32 = -6.0;
/// Noise removal's default amount, in dB (CLN-04).
pub const CLEANUP_NOISE_DEFAULT_DB: f32 = -18.0;
/// De-hum's default harmonic count (CLN-05).
pub const CLEANUP_HUM_DEFAULT_HARMONICS: u8 = 3;
/// De-ess's centre range, in Hz (CLN-06).
pub const CLEANUP_DEESS_MIN_HZ: f32 = 4_000.0;
/// De-ess's centre range, in Hz (CLN-06).
pub const CLEANUP_DEESS_MAX_HZ: f32 = 9_000.0;
/// De-ess's default centre, in Hz (CLN-06).
pub const CLEANUP_DEESS_DEFAULT_HZ: f32 = 4_500.0;
/// De-ess's default amount (CLN-06).
pub const CLEANUP_DEESS_DEFAULT_AMOUNT: f32 = 40.0;
/// The Export sheet's width (EXP-02, design contract § Components).
pub const EXPORT_SHEET_WIDTH: f32 = 440.0;
/// The `?` shortcuts sheet's width (S12a: the Export sheet's 440 pt, centered).
pub const SHORTCUTS_SHEET_WIDTH: f32 = 440.0;
/// The environment override for the export folder, used by tests and headless runs.
pub const EXPORT_DIR_ENV: &str = "AURA_EXPORT_DIR";
/// How often the UI polls a running export for progress and completion.
const EXPORT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How often the UI polls a running model download for progress and completion (D-20).
const MODEL_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How often the UI wakes while a D-18 render (edit refresh, cleanup apply or preview) is pending.
const RENDER_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// The longest [`State::settle_render`] waits for its workers before it stops blocking a test.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long Edit's `OUT` meter holds its peak before the tick decays (Slice 8).
const OUTPUT_PEAK_HOLD_SECS: f64 = 1.2;
/// The `OUT` meter's peak-hold decay per poll once its hold has expired (Slice 8).
const OUTPUT_PEAK_DECAY: f32 = 0.88;

/// One group of the `?` shortcuts sheet (03 § Keyboard).
pub struct ShortcutGroup {
    /// Record, Edit, Selection or Transport.
    pub title: &'static str,
    /// `(keys, what it does)` pairs, in the order the sheet lists them.
    pub rows: &'static [(&'static str, &'static str)],
}

/// The keyboard map from 03 § Keyboard, grouped as the sheet shows it. Related keys share a row
/// so the whole map fits one 440 pt sheet without scrolling in the default window.
pub const SHORTCUT_GROUPS: &[ShortcutGroup] = &[
    ShortcutGroup {
        title: "Record",
        rows: &[
            ("Space", "Record / stop"),
            ("P", "Pause / resume recording"),
            ("B", "Drop marker"),
            ("R", "New recording"),
        ],
    },
    ShortcutGroup {
        title: "Edit",
        rows: &[
            ("Ctrl+Z / Ctrl+Shift+Z", "Undo / redo"),
            ("T / F / N / C", "Trim, fade, normalize, cleanup"),
            ("Shift+F", "Fade out"),
            ("Delete / Backspace", "Ripple delete / silence"),
            ("B", "Drop marker at playhead"),
            ("K", "Show / hide the Markers panel"),
            ("Ctrl+E", "Export audio"),
            ("Ctrl+O", "Open a recording in a new window"),
            ("+ / - / 0 / Shift+Z", "Zoom in / out / fit / to selection"),
            ("?", "Keyboard shortcuts"),
        ],
    },
    ShortcutGroup {
        title: "Selection",
        rows: &[
            ("Ctrl+A", "Select all"),
            ("I / O", "Set selection in / out"),
            ("Esc", "Close a sheet, then clear the selection"),
        ],
    },
    ShortcutGroup {
        title: "Transport",
        rows: &[
            ("Space", "Play / pause"),
            ("Shift+Space", "Play with 1 s pre-roll"),
            ("L", "Loop selection"),
            ("Home / End", "Start / end (clears selection)"),
            ("← / →", "Nudge 10 ms"),
            ("Shift+← / Shift+→", "Nudge 1 s"),
            ("[ / ]", "Previous / next marker"),
            ("M", "Mute monitor"),
        ],
    },
];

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

/// The monitor control the Edit screen pushes onto a freshly opened output stream (EDT-17).
///
/// The real implementation is [`Output`]; tests use a fake so the reopen path is covered
/// without a sound card.
trait MonitorSink {
    fn set_monitor_muted(&self, muted: bool);
}

impl MonitorSink for Output {
    fn set_monitor_muted(&self, muted: bool) {
        Output::set_monitor_muted(self, muted);
    }
}

/// Apply the screen's monitor state to a fresh stream (EDT-17). A device reopen after a failed
/// open takes the same path, and the failure leaves [`State::monitor_muted`] alone, so a muted
/// monitor stays muted.
fn attach_monitor(muted: bool, sink: &impl MonitorSink) {
    sink.set_monitor_muted(muted);
}

/// The loaded half of an Edit screen: the peaks to draw, the take and its playback.
struct Loaded {
    peaks: Peaks,
    /// Kept so a failed device open can rebuild the transport at the same position.
    project: Project,
    /// The current render of the edit list, shared with Export so its worker only encodes and
    /// never blocks on a cleanup render (EXP-09). One copy, held behind an `Arc`.
    rendered: Arc<Wav>,
    /// Integrated loudness and true peak measured off the UI thread (CLN-07, D-18).
    loudness: Option<LoudnessMeasurement>,
    playback: Playback,
    /// The real device error from the last open attempt, shown inline.
    device_error: Option<String>,
}

/// State for the Edit screen.
pub struct State {
    /// The saved WAV this screen shows.
    path: PathBuf,
    /// The take's file name, shown in the toolbar.
    name: String,
    /// Debounced write of the edit list to `<take>.aura` (MOD-04).
    autosave: Autosave,
    /// Held while this window edits its project, so no other window opens the same one.
    project_lock: Option<crate::window::ProjectLock>,
    /// An inline, non-modal load notice (an adjacent project that could not be read).
    notice: Option<String>,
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
    /// Deadline until which the brief `⌭` zero-crossing snap indicator stays visible (EDT-03).
    snap_indicator_until: Option<f64>,
    /// The opposite edge (in frames) held still while a selection-in or selection-out handle is
    /// dragged, so the other edge resizes against it.
    edge_drag_fixed: Option<usize>,
    /// Whether the Fade button's small menu is open (EDT-13).
    fade_menu: bool,
    /// Whether the transport's speed dropdown (the narrow form of the speed ladder) is open.
    speed_menu: bool,
    /// Whether the Normalize popover (peak level slider and Apply) is open (EDT-14).
    normalize_menu: bool,
    /// The peak level Normalize aims for, in dBFS; view state, never saved (EDT-14).
    normalize_db: f32,
    /// Whether the Markers panel is docked beside the lane (EDT-31).
    marker_panel: bool,
    /// The frames of the markers selected in the panel, ascending. Frames, not indices: an
    /// index moves when a marker is added or removed, a frame names the same marker.
    marker_selected: Vec<usize>,
    /// The marker a Shift-click range grows from, by frame.
    marker_anchor: Option<usize>,
    /// The panel's rename field; it edits the one selected marker.
    marker_panel_edit: TextEdit,
    /// Whether the Silence button's popover is open (Silence selection + Truncate silence).
    silence_menu: bool,
    /// Whether the Truncate silence controls inside the Silence popover are expanded.
    truncate_expanded: bool,
    /// Pending Truncate silence detector parameters.
    silence_settings: SilenceSettings,
    /// Removable pause frame ranges cached for the Truncate silence preview bands & readout.
    silence_preview_ranges: Vec<std::ops::Range<usize>>,
    /// Index of the marker currently being renamed/deleted in its ruler popover, if any.
    editing_marker: Option<usize>,
    /// Label editor for `editing_marker`.
    marker_label_edit: TextEdit,
    /// Deferred focus flag so opening the marker popover focuses its label input on next poll.
    marker_focus_pending: bool,
    /// Same deferral for the Markers panel's rename field (double-click a row, EDT-31).
    marker_panel_focus_pending: bool,
    /// Set by `R`: the shell leaves Edit for a fresh Record screen (EDT-23).
    leave: bool,
    /// Bumped after every audio change so the waveform and ruler memos rebuild.
    take_version: u64,
    /// Bumped on every edit-list mutation (D-18). Autosave watches this, not [`take_version`],
    /// so a committed edit is written even while its render is still on a worker.
    edit_version: u64,
    /// The one render worker running now: an edit refresh, a Cleanup apply or a preview (D-18).
    render_job: Option<RenderJob>,
    /// A monotonic id for [`render_job`]; a finished job whose id is no longer current is dropped.
    render_generation: u64,
    /// The view settle (selection, zoom, playhead, gain) a finished edit refresh applies. Kept
    /// until the render lands so the length it reads is the new take's (D-18).
    pending_after: Option<AfterEdit>,
    /// The clip-gain slider value in dB (EDT-19). The displayed value is the gain baked into
    /// the current target range (selection, or the whole take without one).
    gain_db: f32,
    /// The slider value when a gain drag started, so a cancelled drag restores it.
    gain_drag_start: f32,
    /// The bottom-left toast, replaced by each new one and cleared after six seconds.
    toast: Option<Toast>,
    /// Whether the Cleanup sheet is open (CLN-01).
    cleanup_open: bool,
    /// Whether a Cleanup apply is running on a worker (CLN-10, D-18).
    cleanup_applying: bool,
    /// A Cleanup apply worker's error, shown inline with `Try again` (CLN-12).
    cleanup_error: Option<String>,
    /// The pending sheet values. Apply maps this to [`CleanupSettings`].
    cleanup_draft: CleanupDraft,
    /// The one expanded pass row, if any (CLN-03).
    cleanup_expanded: Option<CleanupPass>,
    /// Whether the docked Fine-tune sheet is open (CLN-21). Layout state only: it survives a
    /// resize and is cleared with the dock.
    cleanup_fine_open: bool,
    /// Whether the Start from menu is open (the narrow form of the control, CLN-18).
    cleanup_preset_menu: bool,
    /// The open `+N` pin list: the merged pin's index and its spots (CLN-22).
    cleanup_pin_menu: Option<(usize, Vec<aura_dsp::Spot>)>,
    /// The Auto-detect scan of the take (CLN-17).
    cleanup_scan: CleanupScan,
    /// The draft the dock opened with: the scan proposes only while it is untouched.
    cleanup_draft_initial: CleanupDraft,
    /// The denoiser backend chosen for this run (D-19, D-20); mirrors
    /// [`aura_ai::selection`].
    cleanup_backend: BackendSelection,
    /// Whether the model dropdown in the noise row is open.
    model_menu_open: bool,
    /// The explicit model download running now, if any (D-20).
    model_download: Option<ModelDownloadRun>,
    /// The last download result, shown under the backend picker (D-20).
    model_status: ModelDownloadStatus,
    /// The backend that failed and fell back to the embedded model in the last
    /// render, with its error, so the noise row can say so (D-20).
    cleanup_fallback: Option<(&'static str, String)>,
    /// The before/after divider, 0..=1. Session view state, never saved (CLN-09).
    cleanup_divider: f32,
    /// The cleaned peaks for the current draft, memoized by settings + take version.
    cleanup_preview: RefCell<Option<CleanupPreview>>,
    /// The preview key whose worker failed, so `maybe_start_preview` stops respawning it every
    /// poll (CLN-12). Cleared when the settings/take change or the sheet reopens.
    preview_failed: Option<CleanupPreviewKey>,
    /// The 7 s sample the sheet previews, in frames of the rendered take. Fixed while the sheet is
    /// open so slider changes only redo the sample (CLN-08).
    cleanup_window: Option<(usize, usize)>,
    /// Which segment the audition plays (Original, Cleaned or Removed).
    cleanup_preview_side: CleanupSide,
    /// While Peeking at Original (`\`), the side to return to (CLN-16).
    cleanup_peek_from: Option<CleanupSide>,
    /// A pending debounce: the key that will need a render and when it may start.
    cleanup_preview_due: Option<(CleanupPreviewKey, f64)>,
    /// The dedicated audition output; the main transport is untouched. It loops the chosen side
    /// and takes each new render without stopping (CLN-13, D-29).
    cleanup_audition: Option<LiveAudition>,
    /// The user asked to listen: the loop starts as soon as a sample is ready and survives
    /// every settings change. Cleared by `Stop`, closing the sheet and opening it afresh.
    cleanup_listen: bool,
    /// Per-stage outputs of the sample render, shared with the preview worker, so a change to a
    /// late stage does not re-run the denoiser (CLN-13). Keyed on the input audio, so a take or
    /// window change invalidates it by itself.
    cleanup_stage_cache: Arc<Mutex<StageCache>>,
    /// The Original half's peaks and loudness for the current sample, kept across renders: a
    /// settings change never alters them, so only the first render pays for them (S1).
    cleanup_original: Arc<Mutex<Option<OriginalReadouts>>>,
    /// An output-device failure while starting the audition, shown inline.
    cleanup_preview_error: Option<String>,
    /// Whether the Edit overflow menu is open (EXP-01).
    menu_open: bool,
    /// Whether the Export sheet is open (EXP-02).
    export_open: bool,
    /// Whether the `?` shortcuts sheet is open (03 § Keyboard, S12a).
    shortcuts_open: bool,
    /// A snapshot-only proof that enlarges the fade icons 4× beside their 16 pt versions.
    icon_proof: bool,
    /// Monitor mute (EDT-17). View state: never saved, never in the edit list, never
    /// applied to export. The device callback's gain is the only consumer.
    monitor_muted: bool,
    /// Loop the selection instead of stopping at its out point (`L`, Slice 7). View
    /// state: never saved.
    loop_enabled: bool,
    /// Playback speed multiplier (`1.0`, `1.25`, `1.5`, `2.0`, Slice 7). Playback-only
    /// view state: never saved, never in the edit list, never applied to export.
    playback_rate: f32,
    /// The loudest sample the monitor wrote since the previous poll (Slice 8).
    output_peak: f32,
    /// The decaying peak-hold tick over [`State::output_peak`] (Slice 8).
    output_peak_hold: f32,
    /// Frame clock until which `output_peak_hold` holds before it decays (Slice 8).
    output_peak_hold_until: f64,
    /// The sheet's chosen container: `false` is WAV, `true` is FLAC (EXP-04).
    export_flac: bool,
    /// The WAV encoding the sheet will write (EXP-04: the two formats the writer supports).
    export_wav_format: WavFormat,
    /// Export loudness target, mirrored with Cleanup (EXP-05, D-06).
    export_loudness: Option<LoudnessTarget>,
    /// The file stem field, without an extension; the extension follows the format.
    export_name: TextEdit,
    /// Where the exported file goes: `Documents\Aura Recordings`, or `AURA_EXPORT_DIR`.
    export_dir: PathBuf,
    /// The sheet's current state (idle, exporting, done, cancelled or error).
    export_phase: ExportPhase,
    /// Set when the sheet opens: focus the name field on the next poll, so the keystroke that
    /// opened the sheet never edits the fresh field.
    export_focus_pending: bool,
    /// A real message from the last `Open folder` attempt, shown inline in the done state.
    export_open_error: Option<String>,
    /// `true` exports only the active selection; `false` exports the whole take (Slice 10).
    export_selection_only: bool,
    /// Target sample rate for export: `44_100`, `48_000` or `96_000` (Slice 10).
    export_sample_rate: u32,
    /// Persisted output device ID for playback (`output-device.txt`), or `None` for OS default.
    selected_output_device_id: Option<String>,
    /// Output devices listed when Edit's `···` menu opened (Slice 10).
    output_devices: Vec<aura_audio::OutputDeviceInfo>,
}

/// One Cleanup pass row (CLN-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupPass {
    HighPass,
    Noise,
    Hum,
    DeEss,
    Tone,
    Leveler,
    Loudness,
}

/// A one-click voice preset (Slice 9): it fills the whole [`CleanupDraft`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupPreset {
    Podcast,
    Voiceover,
    Interview,
    CleanRoom,
}

impl CleanupPreset {
    /// The four presets in the sheet's bar order.
    pub const ALL: [Self; 4] = [
        Self::Podcast,
        Self::Voiceover,
        Self::Interview,
        Self::CleanRoom,
    ];

    /// The label shown in the preset bar.
    pub fn label(self) -> &'static str {
        match self {
            Self::Podcast => "Podcast",
            Self::Voiceover => "Voiceover",
            Self::Interview => "Interview",
            Self::CleanRoom => "Clean Room",
        }
    }

    /// The draft this preset fills in one click (plan §6.4.1).
    pub fn draft(self) -> CleanupDraft {
        let defaults = CleanupDraft::default();
        match self {
            Self::Podcast => CleanupDraft {
                high_pass_on: true,
                high_pass_hz: 80.0,
                noise_on: true,
                noise_db: -18.0,
                hum_on: false,
                deess_on: false,
                tone_on: true,
                tone_warmth_db: 2.0,
                tone_presence_db: 3.0,
                tone_air_db: 1.0,
                leveler_on: true,
                leveler_amount: 40.0,
                loudness_on: true,
                loudness_target: LoudnessTarget::Lufs16,
                ..defaults
            },
            Self::Voiceover => CleanupDraft {
                high_pass_on: true,
                high_pass_hz: 80.0,
                noise_on: true,
                noise_db: -12.0,
                hum_on: false,
                deess_on: true,
                deess_center_hz: 6_500.0,
                deess_amount: 35.0,
                tone_on: true,
                tone_warmth_db: 1.0,
                tone_presence_db: 2.0,
                tone_air_db: 2.0,
                leveler_on: true,
                leveler_amount: 30.0,
                loudness_on: true,
                loudness_target: LoudnessTarget::Lufs16,
                ..defaults
            },
            Self::Interview => CleanupDraft {
                high_pass_on: true,
                high_pass_hz: 100.0,
                noise_on: true,
                noise_db: -24.0,
                hum_on: true,
                deess_on: false,
                tone_on: true,
                tone_warmth_db: 0.0,
                tone_presence_db: 3.0,
                tone_air_db: 0.0,
                leveler_on: true,
                leveler_amount: 60.0,
                loudness_on: true,
                loudness_target: LoudnessTarget::Lufs16,
                ..defaults
            },
            Self::CleanRoom => CleanupDraft {
                high_pass_on: true,
                high_pass_hz: 60.0,
                noise_on: true,
                noise_db: -14.0,
                hum_on: false,
                deess_on: false,
                tone_on: false,
                leveler_on: false,
                loudness_on: true,
                loudness_target: LoudnessTarget::Lufs23,
                ..defaults
            },
        }
    }
}

/// The sheet's pending values, including each pass's off switch. Keeping the parameters while a
/// pass is off is what makes toggling it back on restore what the user had (CLN-03).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CleanupDraft {
    pub high_pass_on: bool,
    pub high_pass_hz: f32,
    pub noise_on: bool,
    pub noise_db: f32,
    pub hum_on: bool,
    pub hum_target: HumTarget,
    pub hum_harmonics: u8,
    /// Kept for a reapply; the sheet does not expose it yet.
    pub hum_amount: f32,
    pub deess_on: bool,
    pub deess_center_hz: f32,
    pub deess_amount: f32,
    pub tone_on: bool,
    pub tone_warmth_db: f32,
    pub tone_presence_db: f32,
    pub tone_air_db: f32,
    pub leveler_on: bool,
    pub leveler_amount: f32,
    pub loudness_on: bool,
    pub loudness_target: LoudnessTarget,
}

impl Default for CleanupDraft {
    fn default() -> Self {
        Self {
            high_pass_on: false,
            high_pass_hz: f32::from(DEFAULT_HIGH_PASS_HZ),
            noise_on: false,
            noise_db: CLEANUP_NOISE_DEFAULT_DB,
            hum_on: false,
            hum_target: HumTarget::Auto,
            hum_harmonics: CLEANUP_HUM_DEFAULT_HARMONICS,
            hum_amount: 100.0,
            deess_on: false,
            deess_center_hz: CLEANUP_DEESS_DEFAULT_HZ,
            deess_amount: CLEANUP_DEESS_DEFAULT_AMOUNT,
            tone_on: false,
            tone_warmth_db: 0.0,
            tone_presence_db: 0.0,
            tone_air_db: 0.0,
            leveler_on: false,
            leveler_amount: DEFAULT_LEVELER_AMOUNT,
            loudness_on: false,
            loudness_target: LoudnessTarget::default(),
        }
    }
}

impl CleanupDraft {
    /// Load the applied settings back into the sheet, so reopening shows what ran (CLN-11).
    pub fn from_settings(settings: CleanupSettings) -> Self {
        let defaults = Self::default();
        let hum = settings.de_hum.unwrap_or(DeHumSettings {
            target: defaults.hum_target,
            harmonics: defaults.hum_harmonics,
            amount: defaults.hum_amount,
        });
        let deess = settings.de_ess.unwrap_or(DeEssSettings {
            center_hz: defaults.deess_center_hz,
            amount: defaults.deess_amount,
        });
        let tone = settings.tone.unwrap_or_default();
        let leveler = settings.leveler.unwrap_or(LevelerSettings {
            amount: defaults.leveler_amount,
        });
        Self {
            high_pass_on: settings.high_pass_hz.is_some(),
            high_pass_hz: settings.high_pass_hz.unwrap_or(defaults.high_pass_hz),
            noise_on: settings.noise_removal.is_some(),
            noise_db: settings.noise_removal.unwrap_or(defaults.noise_db),
            hum_on: settings.de_hum.is_some(),
            hum_target: hum.target,
            hum_harmonics: hum.harmonics.clamp(1, 4),
            hum_amount: hum.amount,
            deess_on: settings.de_ess.is_some(),
            deess_center_hz: deess.center_hz,
            deess_amount: deess.amount,
            tone_on: settings.tone.is_some(),
            tone_warmth_db: tone.warmth_db,
            tone_presence_db: tone.presence_db,
            tone_air_db: tone.air_db,
            leveler_on: settings.leveler.is_some(),
            leveler_amount: leveler.amount.clamp(0.0, 100.0),
            loudness_on: settings.loudness.is_some(),
            loudness_target: settings.loudness.unwrap_or(defaults.loudness_target),
        }
    }

    /// The settings Apply would run. An off pass is `None`, which is what makes all-off empty.
    pub fn to_settings(self) -> CleanupSettings {
        CleanupSettings {
            high_pass_hz: self.high_pass_on.then_some(self.high_pass_hz),
            noise_removal: self.noise_on.then(|| {
                self.noise_db
                    .clamp(CLEANUP_NOISE_MIN_DB, CLEANUP_NOISE_MAX_DB)
            }),
            de_hum: self.hum_on.then_some(DeHumSettings {
                target: self.hum_target,
                harmonics: self.hum_harmonics.clamp(1, 4),
                amount: self.hum_amount,
            }),
            de_ess: self.deess_on.then_some(DeEssSettings {
                center_hz: self
                    .deess_center_hz
                    .clamp(CLEANUP_DEESS_MIN_HZ, CLEANUP_DEESS_MAX_HZ),
                amount: self.deess_amount.clamp(0.0, 100.0),
            }),
            tone: self.tone_on.then_some(ToneSettings {
                warmth_db: self.tone_warmth_db.clamp(TONE_MIN_DB, TONE_MAX_DB),
                presence_db: self.tone_presence_db.clamp(TONE_MIN_DB, TONE_MAX_DB),
                air_db: self.tone_air_db.clamp(TONE_MIN_DB, TONE_MAX_DB),
            }),
            leveler: self.leveler_on.then_some(LevelerSettings {
                amount: self.leveler_amount.clamp(0.0, 100.0),
            }),
            loudness: self.loudness_on.then_some(self.loudness_target),
        }
    }

    /// Whether at least one pass is on.
    pub fn any_on(self) -> bool {
        self.high_pass_on
            || self.noise_on
            || self.hum_on
            || self.deess_on
            || self.tone_on
            || self.leveler_on
            || self.loudness_on
    }

    /// Whether `pass` is on.
    pub fn pass_on(self, pass: CleanupPass) -> bool {
        match pass {
            CleanupPass::HighPass => self.high_pass_on,
            CleanupPass::Noise => self.noise_on,
            CleanupPass::Hum => self.hum_on,
            CleanupPass::DeEss => self.deess_on,
            CleanupPass::Tone => self.tone_on,
            CleanupPass::Leveler => self.leveler_on,
            CleanupPass::Loudness => self.loudness_on,
        }
    }

    /// Turn `pass` on or off without touching its parameters.
    pub fn set_pass(&mut self, pass: CleanupPass, on: bool) {
        match pass {
            CleanupPass::HighPass => self.high_pass_on = on,
            CleanupPass::Noise => self.noise_on = on,
            CleanupPass::Hum => self.hum_on = on,
            CleanupPass::DeEss => self.deess_on = on,
            CleanupPass::Tone => self.tone_on = on,
            CleanupPass::Leveler => self.leveler_on = on,
            CleanupPass::Loudness => self.loudness_on = on,
        }
    }
}

/// Whether Apply may run: at least one pass is on (CLN-10, D-24). Each Apply appends a new pass,
/// so settings equal to the last pass are still a valid second pass; `Remove last cleanup`
/// removes a pass instead.
pub fn cleanup_apply_enabled(draft: CleanupDraft) -> bool {
    !draft.to_settings().is_empty()
}

/// Snap a raw divider fraction: the outer 2% becomes exactly 0 or 1 so the labels read 0/100
/// (CLN-09).
pub fn snap_divider(fraction: f32) -> f32 {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.5
    };
    if fraction <= CLEANUP_DIVIDER_SNAP {
        0.0
    } else if fraction >= 1.0 - CLEANUP_DIVIDER_SNAP {
        1.0
    } else {
        fraction
    }
}

/// The divider fraction for a pointer at `x` across `width` (CLN-09).
pub fn divider_from_x(x: f32, width: f32) -> f32 {
    if !(width.is_finite() && width > 0.0) || x.is_nan() {
        return 0.5;
    }
    snap_divider(x / width)
}

/// The Original and Cleaned percentages at `fraction`; the left region is Original and the
/// right region Cleaned, so the labels read 0/100 at the snapped ends (CLN-09).
pub fn divider_labels(fraction: f32) -> (u8, u8) {
    let original = (snap_divider(fraction) * 100.0).round().clamp(0.0, 100.0) as u8;
    (original, 100 - original)
}

/// A memo key over the pending settings, the sampled window and the take version.
/// [`CleanupSettings`] holds floats and no `Hash`, so the key compares each value's bits. The
/// chosen backend is part of the key so switching the denoiser rebuilds the preview (D-19, D-20).
#[derive(Clone, Copy, Debug, PartialEq)]
struct CleanupPreviewKey {
    high_pass: Option<u32>,
    noise: Option<u32>,
    hum: Option<(u8, u8, u32)>,
    deess: Option<(u32, u32)>,
    tone: Option<(u32, u32, u32)>,
    leveler: Option<u32>,
    loudness: Option<LoudnessTarget>,
    /// The backend's stable token, so a switch is a different preview.
    backend: &'static str,
    /// Whether that backend is installed, so a just-downloaded model re-renders.
    ready: bool,
    /// The sampled window in rendered frames (CLN-08).
    window: (usize, usize),
    take_version: u64,
}

impl CleanupPreviewKey {
    fn new(settings: CleanupSettings, take_version: u64, window: (usize, usize)) -> Self {
        let backend = aura_ai::selection();
        Self {
            high_pass: settings.high_pass_hz.map(f32::to_bits),
            noise: settings.noise_removal.map(f32::to_bits),
            hum: settings.de_hum.map(|hum| {
                (
                    hum_target_code(hum.target),
                    hum.harmonics,
                    hum.amount.to_bits(),
                )
            }),
            deess: settings
                .de_ess
                .map(|deess| (deess.center_hz.to_bits(), deess.amount.to_bits())),
            tone: settings.tone.map(|tone| {
                (
                    tone.warmth_db.to_bits(),
                    tone.presence_db.to_bits(),
                    tone.air_db.to_bits(),
                )
            }),
            leveler: settings.leveler.map(|leveler| leveler.amount.to_bits()),
            loudness: settings.loudness,
            backend: backend.key(),
            ready: aura_ai::backend_ready(backend),
            window,
            take_version,
        }
    }
}

fn hum_target_code(target: HumTarget) -> u8 {
    match target {
        HumTarget::Auto => 0,
        HumTarget::Hz50 => 1,
        HumTarget::Hz60 => 2,
    }
}

/// The Auto-detect scan's worker handoff (CLN-17): the result lands once, and `finished` is set
/// after it is stored, so the UI thread never blocks.
struct ScanShared {
    finished: AtomicBool,
    result: Mutex<Option<Result<Findings, String>>>,
}

/// Where the dock's scan stands (CLN-17..CLN-19).
enum CleanupScan {
    /// Not started, or the dock is closed.
    Idle,
    Running(Arc<ScanShared>),
    Done(Findings),
    /// The scan could not run; Start from falls back to the presets and the dock never blocks.
    Failed(String),
}

/// The sampled before/after preview, reused until the settings, window or take change
/// (CLN-08/CLN-09).
struct CleanupPreview {
    key: CleanupPreviewKey,
    original_peaks: Rc<Peaks>,
    cleaned_peaks: Rc<Peaks>,
    /// Original, Cleaned and Removed, back to back, for the audition.
    audition: Arc<Wav>,
    half_frames: usize,
    /// Measured loudness of the Original and Cleaned 7 s sample, for the Loudness row readout.
    original_loudness: Option<LoudnessMeasurement>,
    cleaned_loudness: Option<LoudnessMeasurement>,
}

/// A preview worker's result: the sample's peaks and its audition buffer.
struct CleanupPreviewData {
    original_peaks: Peaks,
    cleaned_peaks: Peaks,
    audition: Wav,
    half_frames: usize,
    original_loudness: Option<LoudnessMeasurement>,
    cleaned_loudness: Option<LoudnessMeasurement>,
}

/// The bottom-left notice after an edit (GLB-02, EDT-12).
struct Toast {
    message: String,
    /// When it disappears, or `f64::INFINITY` for a snapshot scene that must stay visible.
    until: f64,
}

/// Shared with one export worker: progress, the cancel flag, and the finished outcome.
///
/// The UI thread never joins the worker. [`poll`] reads `finished` with acquire ordering and
/// takes the outcome once, so the worker can outlive a closed sheet without the UI blocking.
struct ExportShared {
    /// The reported fraction as `f32` bits, monotonic in `0.0..=1.0` (EXP-09).
    progress: AtomicU32,
    /// Set by `Cancel export`; the worker turns it into a cancelled export that removes `.part`.
    cancel: AtomicBool,
    /// Set once, after the outcome is stored.
    finished: AtomicBool,
    /// The worker's result; present exactly when `finished` is set.
    outcome: Mutex<Option<Result<ExportReport, ExportFailure>>>,
}

impl ExportShared {
    fn new() -> Self {
        Self {
            progress: AtomicU32::new(0.0f32.to_bits()),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
        }
    }

    fn set_progress(&self, fraction: f32) {
        self.progress.store(fraction.to_bits(), Ordering::Relaxed);
    }

    fn progress(&self) -> f32 {
        f32::from_bits(self.progress.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn is_cancelling(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Take the worker's result, if it has one. Only called after `is_finished`.
    fn take_outcome(&self) -> Option<Result<ExportReport, ExportFailure>> {
        self.outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// Why a background export did not produce a file (EXP-11).
enum ExportFailure {
    /// The cancel flag was set; `.part` was removed.
    Cancelled,
    /// The real encoder or file-system message.
    Message(String),
}

/// A running background export: the shared state, the file it will write, and when it started
/// so the sheet can show the EXP-09 time left.
struct ExportRun {
    shared: Arc<ExportShared>,
    path: PathBuf,
    started: f64,
    /// Seconds left, refreshed on each poll from the elapsed time and current progress.
    eta_secs: Option<f64>,
}

/// A finished export, with what the done state shows (EXP-10).
struct ExportDone {
    path: PathBuf,
    file_name: String,
    bytes: u64,
    duration_secs: f64,
}

/// The Export sheet's state machine (EXP-02, EXP-09/10/11).
enum ExportPhase {
    /// The form is editable and `Export audio` can start.
    Idle,
    /// A worker is encoding; the form is locked.
    Running(ExportRun),
    /// The file exists; the sheet shows its name, size and duration.
    Done(ExportDone),
    /// The worker was cancelled and removed the partial file.
    Cancelled,
    /// The real failure message, shown inline with one recovery action.
    Failed(String),
}

/// A running explicit model download (D-20).
struct ModelDownloadRun {
    shared: Arc<ModelDownloadShared>,
    /// The backend the download will enable.
    selection: BackendSelection,
}

/// The last download result for the sheet's status line (D-20).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ModelDownloadStatus {
    /// No download has run for the current choice.
    #[default]
    Idle,
    /// The file is installed and the backend is now the registry's default.
    Installed,
    /// The person pressed `Cancel`; nothing was installed.
    Cancelled,
    /// The real failure message (network, checksum, disk).
    Failed(String),
}

/// How a model download ended (D-20).
enum ModelDownloadOutcome {
    Installed,
    Cancelled,
    Failed(String),
}

/// Shared with one model-download worker (D-20): progress, the cancel flag and the outcome.
///
/// The UI thread never joins the worker. [`poll`] reads `finished` with acquire ordering and
/// takes the outcome once, so the download keeps running while the sheet is closed.
struct ModelDownloadShared {
    /// The reported fraction as `f32` bits, in `0.0..=1.0`. It can step back
    /// when the downloader starts the body over after an interrupted attempt.
    progress: AtomicU32,
    /// Set by `Cancel`; the downloader removes its `.part` file and returns `Cancelled`.
    cancel: AtomicBool,
    /// Set once, after the outcome is stored.
    finished: AtomicBool,
    /// The worker's result; present exactly when `finished` is set.
    outcome: Mutex<Option<ModelDownloadOutcome>>,
}

impl ModelDownloadShared {
    fn new() -> Self {
        Self {
            progress: AtomicU32::new(0.0f32.to_bits()),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
        }
    }

    fn set_progress(&self, fraction: f32) {
        self.progress.store(fraction.to_bits(), Ordering::Relaxed);
    }

    fn progress(&self) -> f32 {
        f32::from_bits(self.progress.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    fn take_outcome(&self) -> Option<ModelDownloadOutcome> {
        self.outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// What a finished render worker produced.
enum RenderOutcome {
    /// A whole-take render: an edit refresh or a stacked Cleanup apply.
    Take(RenderedTake),
    /// A sampled Cleanup preview: peaks and the A/B audition buffer.
    Preview(CleanupPreviewData),
}

/// Shared with one D-18 render worker: the cancel flag and the finished outcome.
///
/// The UI thread never joins the worker. [`poll`] reads `finished` with acquire ordering and
/// takes the outcome once, so a superseded job can finish without the UI blocking on it.
struct RenderShared {
    /// Set when a newer edit replaces this job or a Cleanup apply is cancelled; the result is
    /// then ignored. A render cannot be interrupted mid-flight, so this only skips the outcome.
    cancel: AtomicBool,
    /// Set once, after the outcome is stored.
    finished: AtomicBool,
    /// The worker's result; present exactly when `finished` is set.
    outcome: Mutex<Option<Result<RenderOutcome, String>>>,
}

impl RenderShared {
    fn new() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
        }
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Take the worker's result, if it has one. Only called after `is_finished`.
    fn take_outcome(&self) -> Option<Result<RenderOutcome, String>> {
        self.outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// A rendered take, moved from a worker back to the UI thread (D-18). `Peaks` and `Wav` are plain
/// `Vec` data, so the whole value is `Send`.
struct RenderedTake {
    peaks: Peaks,
    rendered: Arc<Wav>,
    loudness: Option<LoudnessMeasurement>,
    sample_rate: u32,
    channels: u16,
    duration_secs: f64,
    /// `(backend name, error)` for a denoiser that failed and fell back to the
    /// embedded model during this render (D-20). Empty when nothing fell back.
    fallbacks: Vec<(&'static str, String)>,
}

/// What a running render is for; it decides how a finished job is installed (D-18).
enum RenderKind {
    /// A re-render after an edit; `take_version` bumps and [`State::pending_after`] settles the view.
    Refresh,
    /// A Cleanup apply: one new pass over the current rendered take (CLN-10, D-24). `edit_version`
    /// is captured so a project that moved underneath the render is discarded rather than installed.
    Apply {
        settings: CleanupSettings,
        edit_version: u64,
    },
    /// A Cleanup sampled before/after preview, cached under `key` (CLN-08).
    Preview { key: CleanupPreviewKey },
}

/// A running D-18 render: its shared state, generation, start clock and purpose.
struct RenderJob {
    generation: u64,
    shared: Arc<RenderShared>,
    /// When the job started; used to time the apply toast from the press.
    started: f64,
    kind: RenderKind,
}

/// What the UI does to selection, zoom and playhead after a committed edit. None of these is
/// undoable (MOD-05, EDT-28). The settle is deferred until the render lands (D-18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterEdit {
    Keep,
    ClearSelection,
    Trim,
    History,
}

impl AfterEdit {
    /// Whether the selection is cleared as soon as the edit commits (the band can hide before the
    /// render lands, and the deferred apply clears again harmlessly).
    fn clears_selection(self) -> bool {
        matches!(self, AfterEdit::ClearSelection | AfterEdit::Trim)
    }
}

const KEEP_VIEW: AfterEdit = AfterEdit::Keep;

const CLEAR_SELECTION: AfterEdit = AfterEdit::ClearSelection;

const TRIM_VIEW: AfterEdit = AfterEdit::Trim;

/// Shared with one opening worker (D-18): the finished result, moved back to the UI thread.
///
/// The UI thread never joins the worker. [`Opening::poll`] reads `finished` with acquire ordering
/// and takes the outcome once, so the window paints while a large take loads.
struct OpenShared {
    /// Set once, after the outcome is stored.
    finished: AtomicBool,
    /// The worker's result; present exactly when `finished` is set.
    outcome: Mutex<Option<Result<Opened, String>>>,
}

impl OpenShared {
    fn new() -> Self {
        Self {
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
        }
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Take the worker's result, if it has one. Only called after `is_finished`.
    fn take_outcome(&self) -> Option<Result<Opened, String>> {
        self.outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// A take the worker loaded and rendered, ready to become an Edit [`State`] on the UI thread.
struct OpenedTake {
    /// The resolved take path (the source from a project file, or the opened WAV).
    path: PathBuf,
    /// The adjacent or explicit `.aura` file, for the autosave.
    project_file: PathBuf,
    project: Project,
    take: RenderedTake,
    /// A take with no adjacent project is scheduled for its first autosave (MOD-04).
    fresh_take: bool,
    silent: bool,
    /// An inline, non-modal notice (an adjacent project that could not be read, or a renamed
    /// import).
    notice: Option<String>,
    /// The name the toolbar shows instead of the working WAV's: an import's original file name.
    name: Option<String>,
}

/// A take the worker could not read; the real message is shown inline on Edit (a `--open` take is
/// never a shell error, matching [`State::open`]).
struct UnopenedTake {
    path: PathBuf,
    project_file: PathBuf,
    message: String,
    silent: bool,
    notice: Option<String>,
}

/// What an opening worker produced.
enum Opened {
    /// Boxed: the loaded take is far larger than an error, and only one crosses back.
    Take(Box<OpenedTake>),
    Unopened(UnopenedTake),
}

/// How a failed load is described when the shell falls back to Record.
#[derive(Clone, Copy)]
enum FailKind {
    /// A `--open` take; a read failure is an inline Edit error, never a shell error.
    Take,
    /// An explicit `--open-project` file.
    Open,
}

impl FailKind {
    /// The message the shell shows on Record, naming the real reason.
    fn message(self, path: &Path, error: &str) -> String {
        let verb = match self {
            FailKind::Take | FailKind::Open => "Could not open",
        };
        format!("{verb} {}: {error}", path.display())
    }
}

/// A take opening off the UI thread (D-18). The window paints this screen at once; [`Opening::poll`]
/// turns it into the Edit screen when the read, render and peaks land.
pub struct Opening {
    /// The take or project path whose file name the screen shows.
    path: PathBuf,
    /// The take's file name, shown on the opening page.
    name: String,
    /// How a load failure names the file when the shell falls back to Record.
    fail: FailKind,
    /// The one opening worker.
    shared: Arc<OpenShared>,
    /// Set to ask the worker to stop; the cancellation is checked before the read and the render.
    cancel: Arc<AtomicBool>,
    /// When the worker started; [`Opening::settle`] bounds its wait from here.
    started: Instant,
}

/// What a cancelled opening worker reports; the shell restores the screen it came from.
const CANCELLED: &str = "Opening cancelled.";

/// The formats the app can open, for a message a person can act on.
const OPEN_FORMATS: &str = "Aura opens WAV, FLAC, MP3 and .aura projects.";

impl Opening {
    /// Open `path` as the Edit screen: a `.aura` project loads, and a supported audio file first
    /// looks for its adjacent `.aura` (MOD-04, crash recovery) before falling back to an import.
    ///
    /// The precedence is: an adjacent `<take>.aura` wins and the take opens in place exactly as
    /// [`Opening::begin_take`] does, so a take that already has edits — or one Aura itself
    /// recorded — reopens those edits, and a corrupt adjacent project falls back to the WAV with
    /// an inline notice; only a file with no adjacent project is imported into
    /// [`library::imports_dir`] and edited there. Anything the app cannot open at all is the
    /// shell's `Err`, so the window it came from comes back with the reason written on it.
    pub fn begin(path: &Path, silent: bool) -> Self {
        if is_project_file(path) {
            // A `.aura` is a saved project; a load failure is the shell's `Err` (MOD-04).
            Self::start(path.to_path_buf(), FailKind::Open, silent)
        } else if aura_io::is_supported_audio(path) {
            // A take Aura already saved a project for keeps its edit list; importing it would
            // start from the raw audio and lose those edits. The in-place path keeps a corrupt
            // project an inline notice instead of a shell error.
            if autosave::project_path_for_take(path).exists() {
                Self::start(path.to_path_buf(), FailKind::Take, silent)
            } else {
                Self::start_import(path.to_path_buf(), silent)
            }
        } else {
            Self::start_rejected(path.to_path_buf())
        }
    }

    /// Open `path` as a take in place, reading its adjacent `.aura` when there is one. A read
    /// failure is an inline Edit error, never a shell error (the `--open` take behaviour).
    pub fn begin_take(path: &Path, silent: bool) -> Self {
        Self::begin_take_with_markers(path, Vec::new(), silent)
    }

    /// Open `path` as a take in place, installing any markers dropped during recording when no
    /// `.aura` project exists yet.
    pub fn begin_take_with_markers(
        path: &Path,
        markers: Vec<aura_doc::Marker>,
        silent: bool,
    ) -> Self {
        Self::start_with_markers(path.to_path_buf(), FailKind::Take, markers, silent)
    }

    /// Open an explicit `.aura` project. A load failure is the `Err` the shell shows on Record.
    pub fn begin_project(project_file: &Path, silent: bool) -> Self {
        Self::start(project_file.to_path_buf(), FailKind::Open, silent)
    }

    fn start(path: PathBuf, fail: FailKind, silent: bool) -> Self {
        Self::start_with_markers(path, fail, Vec::new(), silent)
    }

    fn start_with_markers(
        path: PathBuf,
        fail: FailKind,
        markers: Vec<aura_doc::Marker>,
        silent: bool,
    ) -> Self {
        let name = display_name(&path);
        let project = matches!(fail, FailKind::Open).then(|| path.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let shared = spawn_opening(path.clone(), project, markers, silent, Arc::clone(&cancel));
        Self {
            path,
            name,
            fail,
            shared,
            cancel,
            started: Instant::now(),
        }
    }

    /// Import a supported audio file into the library, then render it, all on the worker. A
    /// failure is the shell's `Err` (a refused or unreadable file), so the screen the person came
    /// from comes back with the reason rather than being replaced by an error editor.
    fn start_import(origin: PathBuf, silent: bool) -> Self {
        let name = display_name(&origin);
        let cancel = Arc::new(AtomicBool::new(false));
        let shared = spawn_import(origin.clone(), silent, Arc::clone(&cancel));
        Self {
            path: origin,
            name,
            fail: FailKind::Open,
            shared,
            cancel,
            started: Instant::now(),
        }
    }

    /// A path the app cannot open at all. The shell restores the screen it came from and writes
    /// the reason there, so `--open notes.txt` is a notice, not a blank error editor.
    fn start_rejected(path: PathBuf) -> Self {
        Self::preset(path, FailKind::Open, Err(OPEN_FORMATS.to_owned()))
    }

    /// An [`Opening`] whose outcome is already known (nothing is read, nothing is spawned).
    fn preset(path: PathBuf, fail: FailKind, outcome: Result<Opened, String>) -> Self {
        let name = display_name(&path);
        let shared = Arc::new(OpenShared::new());
        *shared
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
        shared.finished.store(true, Ordering::Release);
        Self {
            path,
            name,
            fail,
            shared,
            cancel: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
        }
    }

    /// Ask the worker to stop and ignore its result. Idempotent; the shell restores the screen it
    /// came from when it calls this.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// The take's file name, shown on the opening page.
    pub fn file_name(&self) -> &str {
        &self.name
    }

    /// The worker's result, or `None` while it is still opening. Only the first call after the
    /// worker finishes returns `Some`.
    pub fn poll(&mut self) -> Option<Result<State, String>> {
        if !self.shared.is_finished() {
            return None;
        }
        let outcome = self.shared.take_outcome();
        Some(match outcome {
            Some(Ok(Opened::Take(take))) => {
                // One window per project: a headless run has no other window to guard against.
                let lock = if take.silent {
                    Ok(None)
                } else {
                    crate::window::ProjectLock::acquire(&take.project_file)
                };
                match lock {
                    Ok(lock) => {
                        let mut state = State::from_opened(*take);
                        state.project_lock = lock;
                        Ok(state)
                    }
                    Err(crate::window::Held) => {
                        Err(self.fail.message(&self.path, crate::window::OPEN_ELSEWHERE))
                    }
                }
            }
            Some(Ok(Opened::Unopened(unopened))) => Ok(State::from_unopened(unopened)),
            Some(Err(error)) => Err(self.fail.message(&self.path, &error)),
            None => Err(self.fail.message(&self.path, "the opening worker stopped")),
        })
    }

    /// Block until the worker finishes and return its result. Blocking; [`Opening::settle`] is for
    /// tests and snapshot hooks only (D-18), never a painted frame.
    pub fn settle(&mut self) -> Option<Result<State, String>> {
        let deadline = self.started + SETTLE_TIMEOUT;
        loop {
            if let Some(result) = self.poll() {
                return Some(result);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The opening page: centered label, the take's name and a 2 pt indeterminate line.
    pub fn view(&self, dark: Option<bool>) -> El {
        let theme = Theme::of(dark.unwrap_or(false));
        col()
            .w_full()
            .h_full()
            .fill(theme.canvas)
            .items_center()
            .justify_center()
            .gap(space::MD)
            .child(
                text("Opening take…")
                    .nowrap()
                    .font(theme.ui(16.0, 500.0))
                    .color(theme.text),
            )
            .child(
                text(self.name.as_str())
                    .nowrap()
                    .font(theme.mono(12.0, 500.0))
                    .color(theme.text_muted),
            )
            .child(el().w(240.0).child(export_progress_bar(&theme, 0.4)))
    }
}

impl State {
    /// Open `path` as the Edit screen. A load failure is kept as an inline message.
    ///
    /// `silent` keeps playback device-free (headless runs); a window passes `false` and opens
    /// [`Output`] lazily on the first Play.
    ///
    /// When the take already has an adjacent `<take>.aura`, that project is the source of truth
    /// (MOD-04): opening the take never overwrites the edit list with an empty project. A corrupt
    /// adjacent project falls back to the WAV with an inline notice and *no* pending autosave.
    ///
    /// The read, render and peaks run on an [`Opening`] worker (D-18); this entry point settles it,
    /// so a window's `Opening` screen and this synchronous open share one code path.
    pub fn open(path: &Path, silent: bool) -> Self {
        let mut opening = Opening::begin_take(path, silent);
        match opening.settle() {
            Some(Ok(state)) => state,
            // A take never reports a shell error (an unreadable WAV is already an inline-error
            // State), so these guards only cover a worker that stopped or timed out.
            Some(Err(message)) => {
                Self::unopened(path, autosave::project_path_for_take(path), message, silent)
            }
            None => Self::unopened(
                path,
                autosave::project_path_for_take(path),
                "Timed out opening the take".to_owned(),
                silent,
            ),
        }
    }

    /// Open a saved `.aura` project (MOD-04). The error is the real load message so the shell can
    /// fall back to Record with an inline notice instead of a blank editor. The load and render run
    /// on an [`Opening`] worker; this entry point settles it (D-18).
    pub fn open_project(project_file: &Path, silent: bool) -> Result<Self, String> {
        let mut opening = Opening::begin_project(project_file, silent);
        match opening.settle() {
            Some(result) => result,
            None => Err(format!(
                "Could not open {}: timed out",
                project_file.display()
            )),
        }
    }

    /// The defaults shared by every way into Edit.
    fn base(path: &Path, autosave: Autosave, silent: bool) -> Self {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        // The saved output device is read once per screen; a headless run never opens one.
        let selected_output_device_id = if silent {
            None
        } else {
            load_saved_output_device_from(&output_device_file())
        };
        Self {
            path: path.to_path_buf(),
            name,
            autosave,
            project_lock: None,
            notice: None,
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
            snap_indicator_until: None,
            edge_drag_fixed: None,
            fade_menu: false,
            speed_menu: false,
            normalize_menu: false,
            normalize_db: NORMALIZE_TARGET_DB,
            marker_panel: false,
            marker_selected: Vec::new(),
            marker_anchor: None,
            marker_panel_edit: TextEdit::new(String::new()),
            silence_menu: false,
            truncate_expanded: false,
            silence_settings: SilenceSettings::default(),
            silence_preview_ranges: Vec::new(),
            editing_marker: None,
            marker_label_edit: TextEdit::new(String::new()),
            marker_focus_pending: false,
            marker_panel_focus_pending: false,
            leave: false,
            take_version: 0,
            edit_version: 0,
            render_job: None,
            render_generation: 0,
            pending_after: None,
            gain_db: 0.0,
            gain_drag_start: 0.0,
            toast: None,
            cleanup_open: false,
            cleanup_applying: false,
            cleanup_error: None,
            cleanup_draft: CleanupDraft::default(),
            cleanup_expanded: Some(CleanupPass::Noise),
            cleanup_fine_open: false,
            cleanup_preset_menu: false,
            cleanup_pin_menu: None,
            cleanup_scan: CleanupScan::Idle,
            cleanup_draft_initial: CleanupDraft::default(),
            cleanup_backend: aura_ai::selection(),
            model_menu_open: false,
            model_download: None,
            model_status: ModelDownloadStatus::Idle,
            cleanup_fallback: None,
            cleanup_divider: 0.5,
            cleanup_preview: RefCell::new(None),
            preview_failed: None,
            cleanup_window: None,
            cleanup_preview_side: CleanupSide::Cleaned,
            cleanup_peek_from: None,
            cleanup_preview_due: None,
            cleanup_audition: None,
            cleanup_listen: false,
            cleanup_stage_cache: Arc::new(Mutex::new(StageCache::new())),
            cleanup_original: Arc::new(Mutex::new(None)),
            cleanup_preview_error: None,
            menu_open: false,
            export_open: false,
            shortcuts_open: false,
            icon_proof: false,
            // Monitor mute is per-take view state (EDT-17): a new take starts audible, so a mute
            // from the previous take never carries over into a fresh screen.
            monitor_muted: false,
            loop_enabled: false,
            playback_rate: PLAYBACK_RATES[0],
            output_peak: 0.0,
            output_peak_hold: 0.0,
            output_peak_hold_until: 0.0,
            export_flac: false,
            export_wav_format: WavFormat::Pcm16,
            export_loudness: None,
            export_name: TextEdit::new(String::new()),
            export_dir: export_dir(),
            export_phase: ExportPhase::Idle,
            export_focus_pending: false,
            export_open_error: None,
            export_selection_only: false,
            export_sample_rate: 48_000,
            selected_output_device_id,
            output_devices: Vec::new(),
        }
    }

    /// Build the screen around parts already loaded and rendered on an [`Opening`] worker (D-18).
    /// `fresh_take` schedules the first autosave even before the first edit, so a recorded take
    /// gets its `.aura` file. The player is created from the worker's render, never re-rendered.
    fn from_opened(opened: OpenedTake) -> Self {
        let OpenedTake {
            path,
            project_file,
            project,
            take,
            fresh_take,
            silent,
            notice,
            name,
        } = opened;
        let source = absolute_source(&path);
        let autosave = if fresh_take {
            Autosave::unsaved(project_file, source, 0)
        } else {
            Autosave::new(project_file, source, 0)
        };
        let mut state = Self::base(&path, autosave, silent);
        if let Some(name) = name {
            state.name = name;
        }
        state.notice = notice;
        let RenderedTake {
            peaks,
            rendered,
            loudness,
            sample_rate,
            channels,
            duration_secs,
            fallbacks,
        } = take;
        state.sample_rate = sample_rate;
        state.channels = channels;
        state.duration_secs = duration_secs;
        state.cleanup_fallback = fallbacks.into_iter().next();
        state.view = View::full(duration_secs);
        // Open from the render we already built, so opening does not render a second time (D-18).
        let player = Player::from_rendered(&project, Arc::clone(&rendered));
        state.loaded = Ok(Loaded {
            peaks,
            project,
            rendered,
            loudness,
            playback: Playback::Silent(player),
            device_error: None,
        });
        state.export_loudness = state.applied_cleanup().loudness;
        state.gain_db = state.current_gain_db();
        state
    }

    /// A screen whose take could not be read on the worker; the real message and any adjacent
    /// project notice are shown inline (D-18).
    fn from_unopened(unopened: UnopenedTake) -> Self {
        let UnopenedTake {
            path,
            project_file,
            message,
            silent,
            notice,
        } = unopened;
        let autosave = Autosave::new(project_file, absolute_source(&path), 0);
        let mut state = Self::base(&path, autosave, silent);
        state.loaded = Err(message);
        state.notice = notice;
        state
    }

    /// A screen whose take could not be read; the message is shown inline.
    fn unopened(path: &Path, project_file: PathBuf, message: String, silent: bool) -> Self {
        let autosave = Autosave::new(project_file, absolute_source(path), 0);
        let mut state = Self::base(path, autosave, silent);
        state.loaded = Err(message);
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

    /// The number of edits in the loaded project (the autosaved list).
    pub fn project_edits_len(&self) -> usize {
        self.loaded
            .as_ref()
            .map_or(0, |loaded| loaded.project.edits().len())
    }

    /// The inline load notice when an adjacent project could not be read.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Show a message inline; the shell uses this when it restores a screen after a failed open.
    pub(crate) fn set_notice(&mut self, message: String) {
        self.notice = Some(message);
    }

    /// The title bar's format chip: `48 kHz · Mono · 16-bit` from the real take. Aura records and
    /// mixes 16-bit PCM, so the bit depth is the project's working format, not a guess.
    fn format_label(&self) -> String {
        let mode = if self.channels <= 1 { "Mono" } else { "Stereo" };
        if self.sample_rate == 0 {
            format!("{mode} · 16-bit")
        } else {
            format!("{} · {mode} · 16-bit", format_khz(self.sample_rate))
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
        self.selection_bounds()
            .map(|(start, end)| format_selection_readout(start, end, self.zoom_percent))
    }

    /// The selection's `(start, end)` in seconds, or `None` when it is empty or nothing is loaded.
    fn selection_bounds(&self) -> Option<(f64, f64)> {
        let selection = self.selection?;
        if selection.is_empty() || self.sample_rate == 0 {
            return None;
        }
        let rate = f64::from(self.sample_rate);
        Some((selection.start as f64 / rate, selection.end as f64 / rate))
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

    /// Zoom in (`zoom_in`) or out around `anchor_secs`, keeping it at screen fraction `fraction`
    /// of the viewport (`0.0..=1.0`) so the time under the pointer stays put (Slice 6).
    pub fn zoom_at_time(&mut self, zoom_in: bool, anchor_secs: f64, fraction: f64) {
        if self.sample_rate == 0
            || self.duration_secs <= 0.0
            || !anchor_secs.is_finite()
            || !fraction.is_finite()
        {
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

    /// Shift a zoomed-in viewport horizontally by `delta_secs`, clamped to the take (Slice 6).
    pub fn pan_by_secs(&mut self, delta_secs: f64) {
        if self.zoom_percent <= 100.0 + 1e-9 || self.duration_secs <= 0.0 || !delta_secs.is_finite()
        {
            return;
        }
        let span = self.current_view_span();
        let max_start = (self.duration_secs - span).max(0.0);
        let start = (self.view.start_secs + delta_secs).clamp(0.0, max_start);
        self.view = View {
            start_secs: start,
            end_secs: (start + span).min(self.duration_secs),
        };
    }

    /// Center a zoomed-in viewport on `center_secs`, clamped to the take (Slice 6 minimap drag).
    pub fn pan_to_center_secs(&mut self, center_secs: f64) {
        if self.zoom_percent <= 100.0 + 1e-9
            || self.duration_secs <= 0.0
            || !center_secs.is_finite()
        {
            return;
        }
        let span = self.current_view_span();
        let max_start = (self.duration_secs - span).max(0.0);
        let start = (center_secs - span * 0.5).clamp(0.0, max_start);
        self.view = View {
            start_secs: start,
            end_secs: (start + span).min(self.duration_secs),
        };
    }

    /// The visible span, never longer than the take.
    fn current_view_span(&self) -> f64 {
        self.view.span().min(self.duration_secs)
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
        self.sync_loop_range();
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

    /// Release the drag: a click seeks and clears, a real drag snaps edges to the nearest
    /// zero crossing within 5 ms (EDT-03) and keeps a selection of at least 10 ms (EDT-11).
    /// Returns whether a zero-crossing snap occurred (to arm the 1 s `⌭` indicator).
    fn finish_selection(&mut self, click: bool, click_frame: usize, now: f64) -> bool {
        let anchor = self.drag_anchor.take();
        if click {
            self.selection = None;
            self.snap_indicator_until = None;
            self.seek_frames(click_frame);
            self.sync_gain_readout();
            self.sync_loop_range();
            return false;
        }
        if anchor.is_none() {
            return false;
        }
        let Some(selection) = self.selection else {
            return false;
        };
        let (selection, snapped) = self.snap_selection_edges(selection);
        self.snap_indicator_until = snapped.then_some(now + SNAP_INDICATOR_SECS);
        self.selection = (!selection.is_empty()).then_some(selection);
        self.sync_gain_readout();
        self.sync_loop_range();
        snapped
    }

    /// Snap `selection` edges to the nearest zero crossing within ±5 ms (`ZERO_CROSSING_SNAP_MS`),
    /// after growing a selection that is shorter than `MIN_SELECTION_MS` (EDT-03, EDT-11).
    /// Returns the selection to keep and whether either edge actually snapped.
    fn snap_selection_edges(&self, selection: Selection) -> (Selection, bool) {
        let total = self.take_frames();
        let min_frames =
            ((MIN_SELECTION_MS / 1000.0) * f64::from(self.sample_rate)).ceil() as usize;
        let mut selection = selection;
        if selection.len() < min_frames {
            selection = Selection::new(
                selection.start,
                (selection.start + min_frames).min(total),
                total,
            );
        }

        let Ok(loaded) = &self.loaded else {
            return (selection, false);
        };
        if self.sample_rate == 0 {
            return (selection, false);
        }
        // EDT-03: snap both edges to the nearest zero crossing within ±5 ms.
        let radius =
            ((ZERO_CROSSING_SNAP_MS / 1000.0) * f64::from(self.sample_rate)).round() as usize;
        let channels = usize::from(loaded.rendered.channels);
        let samples = &loaded.rendered.samples;
        let snapped_start =
            snap_zero_crossing_interleaved(samples, channels, selection.start, radius)
                .unwrap_or(selection.start);
        let snapped_end = snap_zero_crossing_interleaved(samples, channels, selection.end, radius)
            .unwrap_or(selection.end);
        if snapped_end > snapped_start
            && (snapped_end - snapped_start) >= min_frames.min(total)
            && (snapped_start != selection.start || snapped_end != selection.end)
        {
            (Selection::new(snapped_start, snapped_end, total), true)
        } else {
            (selection, false)
        }
    }

    /// Start dragging the in (`drag_start_edge`) or out handle, holding the opposite edge still.
    fn begin_edge_drag(&mut self, drag_start_edge: bool) {
        let Some(selection) = self.selection else {
            return;
        };
        self.edge_drag_fixed = Some(if drag_start_edge {
            selection.end
        } else {
            selection.start
        });
    }

    /// Resize the selection against the held edge to `frame`; crossing it normalizes the range.
    fn update_edge_drag(&mut self, frame: usize) {
        let Some(fixed) = self.edge_drag_fixed else {
            return;
        };
        let total = self.take_frames();
        let selection = Selection::new(fixed, frame, total);
        if !selection.is_empty() {
            self.selection = Some(selection);
            self.sync_gain_readout();
        }
    }

    /// Release an edge drag: a cancelled one keeps the live range, otherwise both edges snap to
    /// the nearest zero crossing (EDT-03). Returns whether a snap occurred.
    fn finish_edge_drag(&mut self, cancelled: bool, now: f64) -> bool {
        let Some(_fixed) = self.edge_drag_fixed.take() else {
            return false;
        };
        if cancelled {
            return false;
        }
        let Some(selection) = self.selection else {
            return false;
        };
        let (snapped_selection, snapped) = self.snap_selection_edges(selection);
        self.selection = (!snapped_selection.is_empty()).then_some(snapped_selection);
        self.snap_indicator_until = snapped.then_some(now + SNAP_INDICATOR_SECS);
        self.sync_gain_readout();
        self.sync_loop_range();
        snapped
    }

    /// Clear the selection (Esc, or a click on the waveform).
    fn clear_selection(&mut self) {
        self.selection = None;
        self.snap_indicator_until = None;
        self.sync_gain_readout();
        self.sync_loop_range();
    }

    /// `Ctrl+A` (03 § Keyboard): the whole take as an active selection. An empty take has
    /// nothing to select.
    fn select_whole_take(&mut self) {
        self.selection = select_all(self.take_frames());
        self.sync_gain_readout();
        self.sync_loop_range();
    }

    /// `Home`: the playhead to the start of the take. The spec's "Start" clears the
    /// selection, so this does too.
    fn move_to_start(&mut self) {
        self.selection = None;
        self.seek_frames(0);
        self.sync_gain_readout();
        self.sync_loop_range();
    }

    /// `End`: the playhead to the end of the take, clearing the selection like `Home`.
    fn move_to_end(&mut self) {
        self.selection = None;
        self.seek_frames(self.take_frames());
        self.sync_gain_readout();
        self.sync_loop_range();
    }

    /// `←` / `→` nudge the playhead 10 ms, or 1 s with `Shift`. Clamped to the take; the
    /// selection is kept (03 § Keyboard).
    fn nudge(&mut self, right: bool, one_second: bool) {
        if self.take_frames() == 0 {
            return;
        }
        let step = nudge_step_frames(self.sample_rate, one_second);
        let next = nudge_position(self.position_frames(), right, step, self.take_frames());
        self.seek_frames(next);
    }

    /// `I`: set the selection's in point at the playhead, keeping the out point when it is
    /// after. An inverted pair collapses to an empty range at the playhead.
    fn set_selection_in(&mut self) {
        if self.take_frames() == 0 {
            return;
        }
        let at = self.position_frames();
        self.selection = Some(selection_with_in(self.selection, at, self.take_frames()));
        self.sync_gain_readout();
        self.sync_loop_range();
    }

    /// `O`: set the selection's out point at the playhead, keeping the in point when it is
    /// before. An inverted pair collapses to an empty range at the playhead.
    fn set_selection_out(&mut self) {
        if self.take_frames() == 0 {
            return;
        }
        let at = self.position_frames();
        self.selection = Some(selection_with_out(self.selection, at, self.take_frames()));
        self.sync_gain_readout();
        self.sync_loop_range();
    }

    /// `M` or the speaker button: mute the monitor only (EDT-17). Export and the project are
    /// untouched because the gain lives in the device callback, not in the render.
    fn toggle_monitor(&mut self) {
        self.monitor_muted = !self.monitor_muted;
        if let Ok(loaded) = &self.loaded
            && let Playback::Device(output) = &loaded.playback
        {
            output.set_monitor_muted(self.monitor_muted);
        }
    }

    /// Whether the monitor is muted (EDT-17).
    fn monitor_muted(&self) -> bool {
        self.monitor_muted
    }

    /// `L` or the `↻ Loop` button: loop the selection instead of stopping at its out
    /// point (Slice 7). View state only: never saved, never in the edit list.
    pub fn toggle_loop(&mut self) {
        self.loop_enabled = !self.loop_enabled;
        self.sync_loop_range();
    }

    /// Push the current loop range, in take frames, to whichever transport is playing.
    ///
    /// Runs whenever the selection or the take changes, so a loop always follows the
    /// selection the user sees, and clears itself when there is nothing to loop. A loop
    /// with no range is not a loop: the lit `↻ Loop` button must never mean "no loop", or
    /// playback would run straight past the out point the user last saw (Slice 7).
    fn sync_loop_range(&mut self) {
        let range = self.active_loop_range();
        if self.loop_enabled && range.is_none() {
            // Esc, Home/End or a click dropped the selection under a lit loop: turn it off.
            self.loop_enabled = false;
        }
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        match &mut loaded.playback {
            Playback::Device(output) => output.set_loop_range(range),
            Playback::Silent(player) => player.transport_mut().set_loop_range(range),
            Playback::Unavailable => {}
        }
    }

    /// The range the transport should loop: the selection, but only while the loop is on
    /// and the selection is non-empty (Slice 7). `None` means playback stops at the out
    /// point (or runs to the take's end when nothing is selected).
    fn active_loop_range(&self) -> Option<(usize, usize)> {
        if !self.loop_enabled {
            return None;
        }
        self.selection
            .filter(|selection| !selection.is_empty())
            .map(|selection| (selection.start, selection.end))
    }

    /// `1×` / `1.25×` / `1.5×` / `2×`: natural-pitch playback speed (Slice 7).
    ///
    /// Playback-only view state: the take, its length, its duration and the edit list
    /// are untouched, so nothing here ever bumps [`State::edit_version`]. The rate is
    /// recorded at once because the segmented control draws it, while the device output
    /// rebuilds its buffer on a worker (the old speed keeps playing until it lands, so the
    /// window never freezes on a whole-take stretch).
    pub fn set_playback_rate(&mut self, rate: f32) {
        let rate = if rate.is_finite() {
            rate.clamp(PLAYBACK_RATES[0], PLAYBACK_RATES[PLAYBACK_RATES.len() - 1])
        } else {
            PLAYBACK_RATES[0]
        };
        if (rate - self.playback_rate).abs() < f32::EPSILON {
            return;
        }
        self.playback_rate = rate;
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        // The silent player advances by hand, so its speed is read in `advance`.
        if let Playback::Device(output) = &mut loaded.playback {
            output.set_playback_rate(rate);
        }
        self.last_poll = None;
    }

    /// Take a landed speed change from the output device (Slice 7). Returns whether one did.
    fn poll_playback_rate(&mut self) -> bool {
        match self.loaded.as_mut() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) => output.poll_playback_rate(),
            _ => false,
        }
    }

    /// Whether the device is still preparing a speed change (Slice 7).
    fn playback_rate_pending(&self) -> bool {
        match self.loaded.as_ref() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) => output.pending_playback_rate().is_some(),
            _ => false,
        }
    }

    /// `Shift+Space`: start one second before the selection's in point, or before the
    /// playhead when nothing is selected, so a splice can be heard with its lead-in
    /// (Slice 7).
    pub fn play_preroll(&mut self) {
        let anchor = self
            .selection
            .filter(|selection| !selection.is_empty())
            .map_or_else(|| self.position_frames(), |selection| selection.start);
        let start = anchor.saturating_sub(self.sample_rate as usize);
        self.seek_frames(start);
        if !self.is_playing() {
            self.start_playback();
        }
    }

    /// `?`: open the keyboard map sheet (03 § Keyboard). Pending popovers close first so the
    /// sheet is the only open layer.
    fn open_shortcuts(&mut self) {
        self.shortcuts_open = true;
        self.fade_menu = false;
        self.menu_open = false;
    }

    /// Close the shortcuts sheet from `Esc`, the X or a click outside.
    fn close_shortcuts(&mut self) {
        self.shortcuts_open = false;
    }

    /// Whether the shortcuts sheet is open.
    fn shortcuts_shown(&self) -> bool {
        self.shortcuts_open
    }

    /// Toggle the `···` overflow (EXP-01). Opening it lists the output devices, so the picker
    /// is current the moment the menu is drawn (Slice 10); an enumeration failure is written
    /// inline and leaves the list empty.
    fn open_overflow_menu(&mut self) {
        self.menu_open = !self.menu_open;
        self.fade_menu = false;
        if !self.menu_open {
            return;
        }
        match list_output_devices() {
            Ok(devices) => {
                self.output_devices = devices;
            }
            Err(error) => {
                self.output_devices.clear();
                self.notice = Some(error.to_string());
            }
        }
    }

    /// Switch playback to `id` (`None` is the OS default) from the `···` menu (Slice 10).
    ///
    /// Only a live device is rebuilt: a fresh [`Player`] over the current render carries the
    /// playhead, the play state, the loop and the monitor mute across, and the speed request is
    /// re-issued so the new stream prepares its buffer at the rate the bar shows. A failed open
    /// keeps the old stream running and writes the real error inline, and the chosen ID is only
    /// remembered once the device really opened.
    fn select_output_device(&mut self, id: Option<String>) {
        self.menu_open = false;
        self.fade_menu = false;
        let position = self.position_frames();
        let was_playing = self.is_playing();
        let loop_range = self.active_loop_range();
        let rate = self.playback_rate;
        let muted = self.monitor_muted;
        let Ok(loaded) = &mut self.loaded else {
            self.remember_output_device(id);
            return;
        };
        if !matches!(&loaded.playback, Playback::Device(_)) {
            // Nothing to reopen: the choice applies the next time a device opens.
            self.remember_output_device(id);
            return;
        }
        let mut player = Player::from_rendered(&loaded.project, Arc::clone(&loaded.rendered));
        player.transport_mut().seek_frames(position);
        player.transport_mut().set_loop_range(loop_range);
        let opened = match id.as_deref() {
            Some(device_id) => Output::open_device(player, device_id),
            None => Output::new(player),
        };
        match opened {
            Ok(mut output) => {
                attach_monitor(muted, &output);
                output.set_playback_rate(rate);
                if was_playing {
                    output.play();
                }
                loaded.playback = Playback::Device(Box::new(output));
                loaded.device_error = None;
                self.remember_output_device(id);
                self.last_poll = None;
            }
            Err(error) => {
                // The old stream keeps playing; the real reason is shown inline.
                loaded.device_error = Some(error.to_string());
            }
        }
    }

    /// Remember the chosen output device: the screen field, and `output-device.txt` for the next
    /// launch (a blank file is the OS default). A headless run never writes into a person's
    /// settings.
    fn remember_output_device(&mut self, id: Option<String>) {
        if !rune::is_headless()
            && let Err(error) = save_output_device_to(&output_device_file(), id.as_deref())
        {
            self.notice = Some(format!("Could not save the output device: {error}"));
            self.selected_output_device_id = id;
            return;
        }
        self.selected_output_device_id = id;
    }

    /// Whether a sheet is the top layer (Cleanup, Export or shortcuts). GLB-01 gates the
    /// keyboard on it; the transport uses it too so mouse and keys follow the same rule.
    pub(crate) fn sheet_open(&self) -> bool {
        self.cleanup_open || self.export_open || self.shortcuts_open
    }

    /// Whether a take is loaded and has at least one frame.
    pub(crate) fn has_take(&self) -> bool {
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
                    target: db_to_linear(self.normalize_db),
                },
                KEEP_VIEW,
                format!("Normalized to {:.1} dBFS", self.normalize_db),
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

    /// Commit `edits` as one action and start its re-render on a worker (D-18). The project
    /// stores the whole group behind one undo snapshot (EDT-12), so the 100-state cap counts
    /// the action once. Returns without rendering: [`poll`] installs the result.
    fn commit(&mut self, edits: Vec<Edit>, after: AfterEdit) {
        if edits.is_empty() {
            return;
        }
        match &mut self.loaded {
            Ok(loaded) => loaded.project.push_group(&edits),
            Err(_) => return,
        }
        if after.clears_selection() {
            self.selection = None;
            self.sync_loop_range();
        }
        self.schedule_refresh(after);
    }

    /// Start the edit refresh on a worker, cancelling any previous job (D-18). The view settle is
    /// remembered in [`State::pending_after`] and applied once the render lands.
    fn schedule_refresh(&mut self, after: AfterEdit) {
        let project = match &self.loaded {
            Ok(loaded) => loaded.project.clone(),
            Err(_) => return,
        };
        self.edit_version = self.edit_version.wrapping_add(1);
        self.pending_after = Some(after);
        let shared = spawn_render(project);
        self.start_render(RenderKind::Refresh, shared, 0.0);
    }

    /// Replace the single render job, cancelling whatever was running before it (D-18). A new
    /// generation makes a late result from the old job stale.
    fn start_render(&mut self, kind: RenderKind, shared: Arc<RenderShared>, now: f64) {
        if let Some(job) = self.render_job.take() {
            job.shared.request_cancel();
        }
        self.render_generation = self.render_generation.wrapping_add(1);
        self.render_job = Some(RenderJob {
            generation: self.render_generation,
            shared,
            started: now,
            kind,
        });
    }

    /// Install a finished render: peaks, the cached take for Export, the length and playback
    /// (MOD-02, EXP-09). The expensive DSP already ran on the worker; playback adopts the same
    /// `Arc<Wav>`, so finalize never renders again (D-18).
    fn install_rendered(&mut self, take: RenderedTake) {
        let RenderedTake {
            peaks,
            rendered,
            loudness,
            sample_rate,
            channels,
            duration_secs,
            fallbacks,
        } = take;
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.duration_secs = duration_secs;
        self.cleanup_fallback = fallbacks.into_iter().next();
        self.take_version = self.take_version.wrapping_add(1);
        if let Ok(loaded) = &mut self.loaded {
            loaded.peaks = peaks;
            loaded.loudness = loudness;
            // Hand the same render to playback and to Export: both share one `Arc`, no re-render.
            let Loaded {
                project,
                playback,
                rendered: slot,
                ..
            } = loaded;
            *slot = Arc::clone(&rendered);
            match playback {
                Playback::Device(output) => {
                    output.adopt(project, rendered);
                }
                Playback::Silent(player) => {
                    player.adopt(project, rendered);
                }
                Playback::Unavailable => {}
            }
        }
        self.last_poll = None;
        // A re-render changes the take's length, so the loop range is re-applied (Slice 7).
        self.sync_loop_range();
        if self
            .editing_marker
            .is_some_and(|index| index >= self.markers().len())
        {
            self.editing_marker = None;
        }
        if self.silence_menu && self.truncate_expanded {
            self.recompute_silence_preview();
        }
    }

    /// Settle selection, zoom, playhead and the gain readout after an edit refresh lands (D-18).
    fn apply_after(&mut self, after: AfterEdit) {
        match after {
            AfterEdit::Keep | AfterEdit::ClearSelection => {}
            AfterEdit::Trim => {
                self.seek_frames(0);
                self.zoom_fit();
            }
            AfterEdit::History => {
                let total = self.take_frames();
                if let Some(selection) = self.selection
                    && (selection.end > total || selection.start >= total)
                {
                    self.selection = None;
                }
                if self.position_frames() > total {
                    self.seek_frames(total);
                }
                // The take and the selection may both have changed; keep the loop on what
                // is shown now rather than on the pre-history range (Slice 7).
                self.sync_loop_range();
            }
        }
        self.gain_db = self.current_gain_db();
    }

    /// Install a finished render job, if it has one. Returns whether the screen changed. A job
    /// whose generation is no longer current is discarded, never installed (D-18).
    fn finalize_render_job(&mut self) -> bool {
        let Some(job) = self.render_job.as_ref() else {
            return false;
        };
        if !job.shared.is_finished() {
            return false;
        }
        let job = self.render_job.take().expect("checked above");
        let current = job.generation == self.render_generation;
        let RenderJob {
            generation: _,
            shared,
            started,
            kind,
        } = job;
        let outcome = shared.take_outcome();
        if !current {
            return true;
        }
        match kind {
            RenderKind::Refresh => match outcome {
                Some(Ok(RenderOutcome::Take(take))) => {
                    self.install_rendered(take);
                    if let Some(after) = self.pending_after.take() {
                        self.apply_after(after);
                    }
                }
                _ => self.pending_after = None,
            },
            RenderKind::Apply {
                settings,
                edit_version,
            } => match outcome {
                Some(Ok(RenderOutcome::Take(take))) => {
                    if self.edit_version != edit_version {
                        // The project moved underneath the render; discard the stale take.
                        self.cleanup_applying = false;
                    } else {
                        // D-24: the pass is appended, so pass 2 processes pass 1's output. Append
                        // first, then install: `install_rendered` adopts the worker's take and
                        // records the cache key from this project (D-18).
                        if let Ok(loaded) = &mut self.loaded {
                            loaded.project.push(Edit::Cleanup { settings });
                        }
                        self.install_rendered(take);
                        self.edit_version = self.edit_version.wrapping_add(1);
                        // D-06: Cleanup and Export share one loudness target.
                        self.export_loudness = settings.loudness;
                        self.cleanup_preview.borrow_mut().take();
                        self.preview_failed = None;
                        self.cleanup_preview_due = None;
                        self.cleanup_open = false;
                        self.cleanup_applying = false;
                        self.cleanup_error = None;
                        self.stop_cleanup_audition();
                        self.show_toast("Cleanup applied".to_owned(), started + TOAST_SECS);
                    }
                }
                Some(Err(message)) => {
                    // CLN-12: keep the sheet open and show the real message with Try again.
                    self.cleanup_error = Some(message);
                    self.cleanup_applying = false;
                }
                None => {
                    self.cleanup_error = Some("The cleanup ended without a result".to_owned());
                    self.cleanup_applying = false;
                }
                Some(Ok(RenderOutcome::Preview(_))) => {
                    self.cleanup_error = Some("The cleanup returned a preview".to_owned());
                    self.cleanup_applying = false;
                }
            },
            RenderKind::Preview { key } => match outcome {
                Some(Ok(RenderOutcome::Preview(data))) => {
                    let CleanupPreviewData {
                        original_peaks,
                        cleaned_peaks,
                        audition,
                        half_frames,
                        original_loudness,
                        cleaned_loudness,
                    } = data;
                    let audition = Arc::new(audition);
                    // D-29: a playing loop takes the new render at once, crossfaded at the
                    // playhead, instead of stopping and waiting for another press.
                    if let Some(live) = &mut self.cleanup_audition {
                        live.install(Arc::clone(&audition), half_frames);
                    }
                    *self.cleanup_preview.borrow_mut() = Some(CleanupPreview {
                        key,
                        original_peaks: Rc::new(original_peaks),
                        cleaned_peaks: Rc::new(cleaned_peaks),
                        audition,
                        half_frames,
                        original_loudness,
                        cleaned_loudness,
                    });
                    self.preview_failed = None;
                    self.start_listening_if_wanted();
                }
                // A failed (or empty) preview is latched so `maybe_start_preview` stops
                // respawning it every poll; the lane shows a caption instead (CLN-12).
                Some(Err(_)) | None => self.preview_failed = Some(key),
                Some(Ok(RenderOutcome::Take(_))) => self.preview_failed = Some(key),
            },
        }
        true
    }

    /// Start a sampled preview render when the sheet is open, a pass is on and the cached key is
    /// stale (CLN-08, D-18). The job processes only the fixed 7 s window, never the whole take.
    fn maybe_start_preview(&mut self, now: f64) {
        if !self.cleanup_open || self.cleanup_applying {
            return;
        }
        if self.loaded.is_err() {
            return;
        }
        let settings = self.cleanup_draft.to_settings();
        let Some(window) = self.cleanup_window else {
            return;
        };
        if settings.is_empty() {
            self.stop_cleanup_audition();
            return;
        }
        let key = CleanupPreviewKey::new(settings, self.take_version, window);
        // Only one render runs at a time. A running preview for a different key is superseded
        // (its cancel flag is read between stages); any other job is left alone (CLN-13, S4).
        if let Some(job) = &self.render_job {
            match job.kind {
                RenderKind::Preview { key: running } if running != key => {
                    if let Some(job) = self.render_job.take() {
                        job.shared.request_cancel();
                    }
                }
                _ => return,
            }
        }
        if self.cached_preview_matches(key) {
            return;
        }
        // The loop keeps playing the last render until the new one is ready (D-29).
        if self.preview_failed == Some(key) {
            // Already failed for this exact key; do not respawn on every poll (CLN-12).
            return;
        }
        if now > 0.0 {
            match self.cleanup_preview_due {
                Some((due_key, due)) if due_key == key => {
                    if now < due {
                        return;
                    }
                }
                _ => {
                    // Debounce slider drags: only render after the controls settle.
                    self.cleanup_preview_due = Some((key, now + CLEANUP_PREVIEW_DEBOUNCE));
                    return;
                }
            }
        }
        self.cleanup_preview_due = None;
        let rendered = match &self.loaded {
            Ok(loaded) => Arc::clone(&loaded.rendered),
            Err(_) => return,
        };
        let shared = spawn_cleanup_preview(
            rendered,
            settings,
            window,
            Arc::clone(&self.cleanup_stage_cache),
            Arc::clone(&self.cleanup_original),
        );
        self.start_render(RenderKind::Preview { key }, shared, now);
    }

    /// Whether the preview cache already holds `key`.
    fn cached_preview_matches(&self, key: CleanupPreviewKey) -> bool {
        self.cleanup_preview
            .borrow()
            .as_ref()
            .is_some_and(|cached| cached.key == key)
    }

    /// The current sampled window, or `None` before a take or sheet is ready.
    fn cleanup_window_secs(&self) -> Option<(f64, f64)> {
        let (start, end) = self.cleanup_window?;
        if self.sample_rate == 0 {
            return None;
        }
        let rate = f64::from(self.sample_rate);
        Some((start as f64 / rate, end as f64 / rate))
    }

    /// The sample the sheet will preview (CLN-08): the selection's start with up to 7 s of it,
    /// otherwise 7 s from the playhead, clamped to the take and shifted back near the end.
    fn cleanup_sample_window(&self) -> Option<(usize, usize)> {
        let total = self.take_frames();
        if total == 0 || self.sample_rate == 0 {
            return None;
        }
        let max_frames = (CLEANUP_SAMPLE_SECS * f64::from(self.sample_rate))
            .round()
            .max(1.0) as usize;
        if let Some(selection) = self.selection.filter(|selection| !selection.is_empty()) {
            let start = selection.start.min(total);
            let end = selection
                .end
                .min(total)
                .min(start.saturating_add(max_frames));
            return (end > start).then_some((start, end));
        }
        let position = self.position_frames().min(total);
        let start = if total.saturating_sub(position) >= max_frames {
            position
        } else {
            total.saturating_sub(max_frames)
        };
        let end = start.saturating_add(max_frames).min(total);
        (end > start).then_some((start, end))
    }

    /// The audition buffer and its half length, when the cache matches the current draft and
    /// window. Cloning the `Arc` keeps the buffer alive while the output plays it.
    fn cleanup_audition_buffer(&self) -> Option<(Arc<Wav>, usize)> {
        let settings = self.cleanup_draft.to_settings();
        let window = self.cleanup_window?;
        let key = CleanupPreviewKey::new(settings, self.take_version, window);
        let cached = self.cleanup_preview.borrow();
        let cached = cached.as_ref()?;
        (cached.key == key).then(|| (Arc::clone(&cached.audition), cached.half_frames))
    }

    /// Whether the Preview button can start: a pass is on and the sampled audio is cached.
    fn cleanup_preview_ready(&self) -> bool {
        !self.cleanup_draft.to_settings().is_empty() && self.cleanup_audition_buffer().is_some()
    }

    fn cleanup_audition_is_playing(&self) -> bool {
        self.cleanup_audition
            .as_ref()
            .is_some_and(LiveAudition::is_playing)
    }

    /// Start or stop the looping audition (CLN-08, CLN-13). The main transport stays untouched.
    fn toggle_cleanup_preview(&mut self, tx: &mut Tx) {
        if self.silent {
            self.cleanup_preview_error = Some("Preview needs the app window".to_owned());
            return;
        }
        if self.cleanup_audition_is_playing() {
            self.cleanup_listen = false;
            self.stop_cleanup_audition();
            return;
        }
        self.cleanup_listen = true;
        self.start_listening_if_wanted();
        tx.wake_after(RENDER_POLL_INTERVAL);
    }

    /// Open the audition output and loop the chosen side when the user asked to listen and a
    /// sample matching the draft is cached.
    fn start_listening_if_wanted(&mut self) {
        if !self.cleanup_listen
            || self.silent
            || !self.cleanup_open
            || self.cleanup_audition_is_playing()
        {
            return;
        }
        let Some((buffer, half_frames)) = self.cleanup_audition_buffer() else {
            return;
        };
        self.stop_playback();
        if self.cleanup_audition.is_none() {
            match LiveAudition::new(buffer, half_frames) {
                Ok(audition) => {
                    audition.set_monitor_muted(self.monitor_muted);
                    self.cleanup_audition = Some(audition);
                    self.cleanup_preview_error = None;
                }
                Err(message) => {
                    self.cleanup_listen = false;
                    self.cleanup_preview_error = Some(format!("Preview unavailable: {message}"));
                    return;
                }
            }
        }
        if let Some(audition) = &mut self.cleanup_audition {
            audition.play(self.cleanup_preview_side);
        }
    }

    /// Switch the A/B side. While the loop plays it flips to the other half at the same place in
    /// the sample, with no gap (S5).
    fn set_cleanup_preview_side(&mut self, side: CleanupSide) {
        // Choosing a side by hand ends a Peek: there is nothing left to return to.
        self.cleanup_peek_from = None;
        self.move_cleanup_monitor(side);
    }

    fn move_cleanup_monitor(&mut self, side: CleanupSide) {
        self.cleanup_preview_side = side;
        if let Some(audition) = &mut self.cleanup_audition {
            audition.set_side(side);
        }
    }

    /// `\` (Peek, CLN-16): tap to flip to Original at the same place in the sample, tap again to
    /// go back to the side that was playing. Rune gives no key-up, so this is a toggle, not a hold.
    fn toggle_cleanup_peek(&mut self) {
        let (side, from) = peek_toggle(self.cleanup_preview_side, self.cleanup_peek_from);
        self.cleanup_peek_from = from;
        self.move_cleanup_monitor(side);
    }

    /// Stop and release the audition output, leaving the main transport alone.
    fn stop_cleanup_audition(&mut self) {
        if let Some(mut audition) = self.cleanup_audition.take() {
            audition.pause();
        }
    }

    /// Poll the audition; returns whether the UI changed.
    fn poll_cleanup_audition(&mut self) -> bool {
        self.cleanup_audition
            .as_mut()
            .is_some_and(LiveAudition::poll)
    }

    /// Cancel the running Preview or Apply job (CLN-10 `Cancel`, closing the sheet). An edit
    /// refresh is never cancelled here: it has already committed to the project.
    fn cancel_cleanup_job(&mut self) {
        let is_cleanup = self.render_job.as_ref().is_some_and(|job| {
            matches!(
                job.kind,
                RenderKind::Apply { .. } | RenderKind::Preview { .. }
            )
        });
        if is_cleanup && let Some(job) = self.render_job.take() {
            job.shared.request_cancel();
        }
        self.cleanup_preview_due = None;
        self.cleanup_listen = false;
        self.stop_cleanup_audition();
        // The worker holds this lock for a whole stage, denoiser included, so the UI thread
        // never waits on it. A busy cache is simply left alone: it is keyed on the input audio,
        // so a stale entry can never be served, it only keeps its memory until the next clear.
        match self.cleanup_stage_cache.try_lock() {
            Ok(mut cache) => cache.clear(),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner().clear(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if let Ok(mut original) = self.cleanup_original.try_lock() {
            original.take();
        }
    }

    /// `Cancel` during a Cleanup apply: drop the job's result and leave the project and the sheet
    /// untouched (CLN-10).
    fn cancel_cleanup_apply(&mut self) {
        if let Some(job) = self.render_job.take()
            && matches!(job.kind, RenderKind::Apply { .. })
        {
            job.shared.request_cancel();
        }
        self.cleanup_applying = false;
        self.cleanup_error = None;
        self.cleanup_preview_due = None;
        self.stop_cleanup_audition();
    }

    /// The Edit screen's processing label while a D-18 job runs (CLN-08, CLN-10): `Processing…`
    /// for an edit refresh, `Applying…` for a Cleanup apply, otherwise `None`.
    pub fn processing_label(&self) -> Option<&'static str> {
        match self.render_job.as_ref().map(|job| &job.kind) {
            Some(RenderKind::Refresh) => Some("Processing…"),
            Some(RenderKind::Apply { .. }) => Some("Applying…"),
            Some(RenderKind::Preview { .. }) | None => None,
        }
    }

    /// Choose the denoise backend from the Cleanup sheet's model list (D-19, D-20).
    ///
    /// The switch is immediate and remembered for the next launch. An external backend whose
    /// files are missing is still selectable: the registry falls back to the embedded model until
    /// the model is downloaded, and the sheet says so.
    fn choose_backend(&mut self, selection: BackendSelection) {
        if self.cleanup_backend == selection {
            return;
        }
        self.cleanup_backend = selection;
        self.model_status = ModelDownloadStatus::Idle;
        if let Err(error) = aura_ai::select(selection) {
            self.model_status = ModelDownloadStatus::Failed(format!(
                "The backend works now, but this choice will not survive a restart: {error}"
            ));
        }
        self.refresh_after_backend_change();
    }

    /// Re-render the take when the denoise backend changed under an applied Cleanup (D-20): the
    /// stored Cleanup edit runs whatever backend is current, so the waveform must follow.
    fn refresh_after_backend_change(&mut self) {
        if self.applied_cleanup().noise_removal.is_some() {
            self.schedule_refresh(KEEP_VIEW);
        }
    }

    /// The running download's fraction, or `None` when nothing downloads.
    fn model_download_progress(&self) -> Option<f32> {
        self.model_download
            .as_ref()
            .map(|run| run.shared.progress())
    }

    /// Start the explicit download for the chosen external backend (D-20).
    ///
    /// Nothing downloads on its own: this runs only from a press on `Download`. The sheet stays
    /// usable, the progress bar follows real bytes, and `Cancel` sets the worker's flag, which
    /// removes the partial file.
    fn start_model_download(&mut self, tx: &mut Tx) {
        if self.model_download.is_some() {
            return;
        }
        let Some(model) = aura_ai::models::for_selection(self.cleanup_backend) else {
            return;
        };
        self.model_status = ModelDownloadStatus::Idle;
        let shared = spawn_model_download(model);
        self.model_download = Some(ModelDownloadRun {
            shared,
            selection: model.selection,
        });
        tx.wake_after(MODEL_POLL_INTERVAL);
    }

    /// `Download` on one row of the model dropdown: make that model the choice, then start its
    /// explicit download (D-20). Nothing downloads without this press.
    fn download_model(&mut self, selection: BackendSelection, tx: &mut Tx) {
        if self.model_download.is_some() {
            return;
        }
        self.choose_backend(selection);
        self.start_model_download(tx);
    }

    /// `Cancel`: the worker removes its `.part` and reports `Cancelled`.
    fn cancel_model_download(&mut self) {
        if let Some(run) = &self.model_download {
            run.shared.request_cancel();
        }
    }

    /// Install a finished download's outcome and make the new tool active. Returns whether the
    /// state changed.
    fn finish_model_download(&mut self) -> bool {
        let Some(run) = &self.model_download else {
            return false;
        };
        if !run.shared.is_finished() {
            return false;
        }
        let installed = run.selection;
        let outcome = run.shared.take_outcome();
        self.model_download = None;
        match outcome {
            Some(ModelDownloadOutcome::Installed) => {
                // The registry slot must be rebuilt so the just-installed tool is the default
                // (D-20). The choice itself was saved when it was picked.
                aura_ai::select_for_session(self.cleanup_backend);
                if self.cleanup_backend != installed {
                    // The person moved to another backend while this one downloaded; keep its
                    // status quiet and do not report it as active.
                    self.model_status = ModelDownloadStatus::Idle;
                } else if aura_ai::backend_ready(installed) {
                    self.model_status = ModelDownloadStatus::Installed;
                    self.refresh_after_backend_change();
                } else {
                    // The download succeeded but the file is not where the
                    // backend looks for it; say so instead of claiming it is in use.
                    self.model_status = ModelDownloadStatus::Failed(format!(
                        "The {} file was installed, but it is not where the backend looks for \
                         it. Check the tools folder beside the app.",
                        installed.display_name()
                    ));
                }
            }
            Some(ModelDownloadOutcome::Cancelled) => {
                self.model_status = ModelDownloadStatus::Cancelled;
            }
            Some(ModelDownloadOutcome::Failed(message)) => {
                self.model_status = ModelDownloadStatus::Failed(message);
            }
            None => {
                self.model_status =
                    ModelDownloadStatus::Failed("The download ended without a result".to_owned());
            }
        }
        true
    }

    /// Wait for any edit/apply and any preview worker to finish and install their result through
    /// the same path [`poll`] uses. Blocking; tests and snapshot hooks only (D-18).
    pub fn settle_render(&mut self) {
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        loop {
            self.finalize_render_job();
            self.poll_cleanup_scan();
            self.maybe_start_preview(0.0);
            if self.render_job.is_none() && !self.cleanup_scan_running() {
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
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

    /// The last Cleanup pass's settings, or all-off when the project has none (CLN-11). Reopening
    /// loads these into the draft for the next pass.
    fn applied_cleanup(&self) -> CleanupSettings {
        self.loaded
            .as_ref()
            .ok()
            .and_then(|loaded| {
                loaded
                    .project
                    .edits()
                    .iter()
                    .rev()
                    .find_map(|edit| match edit {
                        Edit::Cleanup { settings } => Some(*settings),
                        _ => None,
                    })
            })
            .unwrap_or_default()
    }

    /// How many Cleanup passes the edit list holds (D-24).
    fn cleanup_pass_count(&self) -> usize {
        self.loaded.as_ref().ok().map_or(0, |loaded| {
            loaded
                .project
                .edits()
                .iter()
                .filter(|edit| matches!(edit, Edit::Cleanup { .. }))
                .count()
        })
    }

    /// Whether the take already carries a cleanup pass (CLN-11: `Applied`).
    fn has_applied_cleanup(&self) -> bool {
        self.cleanup_pass_count() > 0
    }

    /// Whether Apply may run now (CLN-10). Disabled if no pass is on, or while an edit render (a
    /// `Refresh`) or another Apply owns the worker; a preview render never blocks Apply (starting
    /// Apply supersedes it). Blocking a running `Refresh` keeps `loaded.rendered` from going stale
    /// while Export looks startable.
    fn cleanup_can_apply(&self) -> bool {
        let blocked = self
            .render_job
            .as_ref()
            .is_some_and(|job| matches!(job.kind, RenderKind::Refresh | RenderKind::Apply { .. }));
        !blocked && cleanup_apply_enabled(self.cleanup_draft)
    }

    /// Open the sheet with the applied settings loaded (CLN-01, CLN-11). The first row opens so
    /// its amount is immediately visible; pending changes never survive a close.
    pub fn open_cleanup(&mut self) {
        if !self.has_take() {
            return;
        }
        self.stop_playback();
        self.cancel_cleanup_job();
        self.cleanup_open = true;
        self.cleanup_applying = false;
        self.fade_menu = false;
        self.silence_menu = false;
        self.editing_marker = None;
        self.cleanup_error = None;
        self.preview_failed = None;
        self.menu_open = false;
        self.cleanup_draft = CleanupDraft::from_settings(self.applied_cleanup());
        // D-06: reflect a loudness target chosen in Export.
        if let Some(target) = self.export_loudness {
            self.cleanup_draft.loudness_on = true;
            self.cleanup_draft.loudness_target = target;
        }
        self.cleanup_expanded = Some(CleanupPass::Noise);
        self.cleanup_fine_open = false;
        self.cleanup_preset_menu = false;
        self.cleanup_pin_menu = None;
        self.model_menu_open = false;
        self.cleanup_preview.borrow_mut().take();
        self.cleanup_window = self.cleanup_sample_window();
        self.cleanup_preview_side = CleanupSide::Cleaned;
        self.cleanup_peek_from = None;
        self.cleanup_preview_due = None;
        self.cleanup_preview_error = None;
        self.stop_cleanup_audition();
        self.cleanup_draft_initial = self.cleanup_draft;
        self.start_cleanup_scan();
    }

    /// Close the sheet and discard pending changes (CLN-01). A running apply or preview is
    /// cancelled; the project is untouched because Apply only mutates it once the render lands.
    pub fn close_cleanup(&mut self) {
        self.cancel_cleanup_job();
        self.cleanup_open = false;
        self.cleanup_scan = CleanupScan::Idle;
        self.cleanup_fine_open = false;
        self.cleanup_preset_menu = false;
        self.cleanup_pin_menu = None;
        self.model_menu_open = false;
        self.cleanup_applying = false;
        self.cleanup_error = None;
        self.cleanup_preview_due = None;
        self.cleanup_preview_error = None;
        self.stop_cleanup_audition();
    }

    /// A pin moves the sample window to the spot it marks (CLN-22). The draft and the monitor
    /// stay; the loop restarts on the new render (D-29).
    fn jump_cleanup_to(&mut self, secs: f32) {
        self.cleanup_pin_menu = None;
        let Some(window) = window_around(
            secs,
            self.take_frames(),
            self.sample_rate,
            CLEANUP_SAMPLE_SECS,
        ) else {
            return;
        };
        if self.cleanup_window == Some(window) {
            return;
        }
        self.cleanup_window = Some(window);
        self.cleanup_preview_due = None;
        if self.cleanup_audition_is_playing() {
            self.cleanup_listen = true;
        }
        self.stop_cleanup_audition();
    }

    /// `Esc` in the dock (GLB-01): the innermost layer goes first. A Peek, then the preset and
    /// pin menus, then the model menu, then the Fine-tune sheet, then the dock itself, which
    /// reverts the draft.
    fn dismiss_cleanup_layer(&mut self) {
        if let Some(previous) = self.cleanup_peek_from.take() {
            self.move_cleanup_monitor(previous);
        } else if self.cleanup_pin_menu.take().is_some() {
            // The pin list floats over the lane, so it is the innermost layer.
        } else if self.cleanup_preset_menu {
            self.cleanup_preset_menu = false;
        } else if self.model_menu_open {
            self.model_menu_open = false;
        } else if self.cleanup_fine_open {
            self.cleanup_fine_open = false;
        } else {
            self.close_cleanup();
        }
    }

    /// Move the Strength macro (CLN-14): every repair follower moves with it.
    fn set_cleanup_strength(&mut self, strength: f32) {
        apply_strength(&mut self.cleanup_draft, strength);
    }

    /// Start the Auto-detect scan of the take on a worker (CLN-17). It reads at most twelve
    /// 5 s slices, so it is quick, but it still never runs on the UI thread. Closing the dock
    /// drops the handle: the worker finishes harmlessly and nobody reads its result.
    fn start_cleanup_scan(&mut self) {
        let Ok(loaded) = &self.loaded else {
            self.cleanup_scan = CleanupScan::Idle;
            return;
        };
        let rendered = Arc::clone(&loaded.rendered);
        let shared = Arc::new(ScanShared {
            finished: AtomicBool::new(false),
            result: Mutex::new(None),
        });
        let worker = Arc::clone(&shared);
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                analyze(mono_samples(&rendered).as_ref(), rendered.sample_rate)
            }))
            .map_err(|payload| format!("The scan stopped: {}", panic_payload_text(payload)));
            *worker
                .result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
            worker.finished.store(true, Ordering::Release);
        });
        self.cleanup_scan = CleanupScan::Running(shared);
    }

    fn cleanup_scan_running(&self) -> bool {
        matches!(self.cleanup_scan, CleanupScan::Running(_))
    }

    /// Adopt a finished scan; returns whether the UI changed (CLN-17).
    fn poll_cleanup_scan(&mut self) -> bool {
        if !self.cleanup_open {
            self.cleanup_scan = CleanupScan::Idle;
            return false;
        }
        let CleanupScan::Running(shared) = &self.cleanup_scan else {
            return false;
        };
        if !shared.finished.load(Ordering::Acquire) {
            return false;
        }
        let result = shared
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match result {
            Some(Ok(findings)) => {
                self.cleanup_scan = CleanupScan::Done(findings);
                self.propose_from_scan();
            }
            Some(Err(message)) => self.cleanup_scan = CleanupScan::Failed(message),
            None => {
                self.cleanup_scan =
                    CleanupScan::Failed("The scan ended without a result".to_owned());
            }
        }
        true
    }

    /// A finished scan sets the draft to its proposal and starts the cleaned loop by itself
    /// (CLN-17, Q1), but only while the user has not touched the draft: a change made during the
    /// scan wins. A clean take stays on Original, with nothing to play.
    fn propose_from_scan(&mut self) {
        // A take that already has cleanup keeps its draft: the scan only informs the chips.
        if self.cleanup_applying
            || self.cleanup_draft != self.cleanup_draft_initial
            || !self.cleanup_draft.to_settings().is_empty()
        {
            return;
        }
        let CleanupScan::Done(findings) = &self.cleanup_scan else {
            return;
        };
        let proposal = suggest(findings);
        if proposal.is_empty() {
            self.cleanup_preview_side = CleanupSide::Original;
            return;
        }
        // The proposal is only a draft: Export's loudness target follows it once the user
        // applies it or picks it from Start from, never from merely opening the dock.
        self.cleanup_draft = CleanupDraft::from_settings(proposal);
        self.cleanup_preview_side = CleanupSide::Cleaned;
        self.cleanup_listen = true;
    }

    /// The scan's findings, once it has finished.
    fn cleanup_findings(&self) -> Option<&Findings> {
        match &self.cleanup_scan {
            CleanupScan::Done(findings) => Some(findings),
            _ => None,
        }
    }

    /// Whether the scan has something to propose (CLN-18: `Suggested` only then).
    fn cleanup_has_suggestion(&self) -> bool {
        self.cleanup_findings()
            .is_some_and(|findings| !suggest(findings).is_empty())
    }

    /// Which Start from choice the draft currently equals, if any (CLN-18).
    fn cleanup_start_selected(&self) -> Option<StartFrom> {
        let settings = self.cleanup_draft.to_settings();
        if settings.is_empty() {
            return Some(StartFrom::Nothing);
        }
        if let Some(findings) = self.cleanup_findings()
            && suggest(findings) == settings
        {
            return Some(StartFrom::Suggested);
        }
        self.active_cleanup_preset()
            .and_then(|index| CleanupPreset::ALL.get(index).copied())
            .map(StartFrom::Preset)
    }

    /// Fill the draft from a Start from choice (CLN-18).
    fn start_cleanup_from(&mut self, from: StartFrom) {
        match from {
            StartFrom::Suggested => {
                let Some(findings) = self.cleanup_findings() else {
                    return;
                };
                let proposal = suggest(findings);
                self.cleanup_draft = CleanupDraft::from_settings(proposal);
                // D-06: the Export target mirrors Cleanup's loudness row.
                self.export_loudness = proposal.loudness;
            }
            StartFrom::Preset(preset) => self.apply_cleanup_preset(preset),
            StartFrom::Nothing => {
                self.cleanup_draft = CleanupDraft::default();
                self.export_loudness = None;
            }
        }
    }

    /// A Found chip turns its pass on or off (CLN-19), keeping the pass's values.
    fn toggle_cleanup_found(&mut self, kind: FindingKind) {
        let pass = found_pass(kind);
        let next = !self.cleanup_draft.pass_on(pass);
        self.set_cleanup_pass(pass, next);
    }

    /// Toggle one pass, keeping its parameters for the next toggle-on (CLN-03).
    fn set_cleanup_pass(&mut self, pass: CleanupPass, on: bool) {
        self.cleanup_draft.set_pass(pass, on);
        if pass == CleanupPass::Loudness {
            self.export_loudness = on.then_some(self.cleanup_draft.loudness_target);
        }
    }

    /// Expand one pass row, or collapse it when it is already open (CLN-03: one at a time).
    fn toggle_cleanup_row(&mut self, pass: CleanupPass) {
        self.cleanup_expanded = (self.cleanup_expanded != Some(pass)).then_some(pass);
    }

    /// The index in [`CleanupPreset::ALL`] of the preset the draft still equals, if any. A hand
    /// edit to any row makes the draft differ, which clears the highlight.
    fn active_cleanup_preset(&self) -> Option<usize> {
        CleanupPreset::ALL
            .iter()
            .position(|preset| preset.draft() == self.cleanup_draft)
    }

    /// Fill the whole draft from a one-click preset (Slice 9). The debounced preview then
    /// re-renders because the settings, and so the preview key, changed.
    pub(crate) fn apply_cleanup_preset(&mut self, preset: CleanupPreset) {
        self.cleanup_draft = preset.draft();
        if self.cleanup_draft.loudness_on {
            // D-06: the Export target mirrors Cleanup's loudness row.
            self.export_loudness = Some(self.cleanup_draft.loudness_target);
        }
    }

    /// `Fill with room tone` (Slice 9): replace the selection with a room-tone tile borrowed
    /// from the take's quietest window. Returns the toast message, or `None` with no selection.
    fn apply_room_tone(&mut self) -> Option<String> {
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
        let seconds = (end - start) as f64 / f64::from(self.sample_rate.max(1));
        self.commit(
            vec![Edit::RoomTone {
                range: Range::new(start, end),
            }],
            KEEP_VIEW,
        );
        Some(format!("Filled {seconds:.1} s with room tone"))
    }

    /// The sampled before/after peaks for the pending settings, from the cache only (CLN-08,
    /// D-18). The render itself runs on a worker and is cached by [`poll`]; this never renders or
    /// mutates the cache.
    fn cleanup_preview_peaks(&self) -> Option<(Rc<Peaks>, Rc<Peaks>)> {
        let settings = self.cleanup_draft.to_settings();
        let window = self.cleanup_window?;
        if settings.is_empty() {
            return None;
        }
        let key = CleanupPreviewKey::new(settings, self.take_version, window);
        let cached = self.cleanup_preview.borrow();
        let cached = cached.as_ref()?;
        (cached.key == key).then(|| {
            (
                Rc::clone(&cached.original_peaks),
                Rc::clone(&cached.cleaned_peaks),
            )
        })
    }

    /// Measured loudness of the cached 7 s preview sample (Original, Cleaned).
    fn cleanup_preview_loudness(
        &self,
    ) -> Option<(Option<LoudnessMeasurement>, Option<LoudnessMeasurement>)> {
        let settings = self.cleanup_draft.to_settings();
        let window = self.cleanup_window?;
        if settings.is_empty() {
            return None;
        }
        let key = CleanupPreviewKey::new(settings, self.take_version, window);
        let cached = self.cleanup_preview.borrow();
        let cached = cached.as_ref()?;
        (cached.key == key).then_some((cached.original_loudness, cached.cleaned_loudness))
    }

    /// Integrated loudness of the current rendered take, computed off the UI thread.
    fn take_loudness(&self) -> Option<LoudnessMeasurement> {
        self.loaded.as_ref().ok().and_then(|loaded| loaded.loudness)
    }

    /// Whether a preview render is running for the open sheet, so the lane can show `Processing…`.
    fn preview_is_processing(&self) -> bool {
        self.render_job
            .as_ref()
            .is_some_and(|job| matches!(job.kind, RenderKind::Preview { .. }))
    }

    /// Whether the preview for the current draft already failed, so the lane shows `Preview failed`
    /// instead of silently retrying every poll (CLN-12, D-18).
    fn preview_failed_for_current(&self) -> bool {
        let settings = self.cleanup_draft.to_settings();
        let Some(window) = self.cleanup_window else {
            return false;
        };
        !settings.is_empty()
            && self.preview_failed
                == Some(CleanupPreviewKey::new(settings, self.take_version, window))
    }

    /// Start a Cleanup apply on a worker: one new pass over the current rendered take (CLN-10,
    /// D-24). The edit is appended only when the render lands in [`State::finalize_render_job`].
    fn start_cleanup_apply(&mut self, now: f64) {
        if !self.cleanup_can_apply() {
            self.cleanup_applying = false;
            return;
        }
        let settings = self.cleanup_draft.to_settings();
        let rendered = match &self.loaded {
            Ok(loaded) => Arc::clone(&loaded.rendered),
            Err(_) => {
                self.cleanup_applying = false;
                return;
            }
        };
        let edit_version = self.edit_version;
        self.stop_cleanup_audition();
        self.cleanup_error = None;
        self.cleanup_applying = true;
        let shared = spawn_cleanup_apply(rendered, settings);
        self.start_render(
            RenderKind::Apply {
                settings,
                edit_version,
            },
            shared,
            now,
        );
    }

    /// Ask Apply to run: start the worker and repaint so `Applying…` is visible while it runs.
    fn request_cleanup_apply(&mut self, tx: &mut Tx) {
        if !self.cleanup_can_apply() {
            return;
        }
        self.start_cleanup_apply(tx.clock());
        tx.wake_after(RENDER_POLL_INTERVAL);
    }

    /// Remove the most recent cleanup pass, keeping one undo step (CLN-11, D-24). Earlier passes
    /// stay. The re-render runs on a worker.
    fn remove_cleanup(&mut self, now: f64) {
        if !self.has_applied_cleanup() {
            return;
        }
        self.cancel_cleanup_job();
        let removed = match &mut self.loaded {
            Ok(loaded) => loaded.project.remove_last_cleanup(),
            Err(_) => false,
        };
        if !removed {
            return;
        }
        let remaining = self.cleanup_pass_count();
        self.export_loudness = self.applied_cleanup().loudness;
        self.cleanup_preview.borrow_mut().take();
        self.cleanup_draft = CleanupDraft::default();
        self.cleanup_open = false;
        self.cleanup_applying = false;
        self.cleanup_error = None;
        self.preview_failed = None;
        self.cleanup_preview_due = None;
        self.stop_cleanup_audition();
        let message = if remaining == 0 {
            "Cleanup removed"
        } else {
            "Last cleanup removed"
        };
        self.show_toast(message.to_owned(), now + TOAST_SECS);
        self.schedule_refresh(AfterEdit::Keep);
    }

    /// Drag the before/after divider to `fraction` (CLN-09). Session view state only.
    fn set_cleanup_divider(&mut self, fraction: f32) {
        self.cleanup_divider = snap_divider(fraction);
    }

    // --- Autosave (MOD-04) -----------------------------------------------------------------

    /// Poll the debounced autosave over the current edit-list version. Returns whether the
    /// toolbar or error row changed. Uses [`edit_version`], not the render's take version, so a
    /// committed edit is saved even before its render lands (D-18, MOD-04).
    fn tick_autosave(&mut self, now: f64) -> bool {
        let project = self.loaded.as_ref().ok().map(|loaded| &loaded.project);
        self.autosave.tick(self.edit_version, now, project)
    }

    /// `Retry` in the inline autosave error row.
    fn retry_autosave(&mut self) {
        self.autosave.retry();
    }

    /// How long until the autosave needs another poll, if it is pending.
    fn autosave_wake(&self, now: f64) -> Option<Duration> {
        self.autosave.next_wake(now)
    }

    /// A `--scene cleanup` hook: open the sheet with a pass on and a divider that shows both
    /// sides, for the light-theme snapshot.
    pub fn scene_cleanup(&mut self) {
        if !self.has_take() {
            return;
        }
        self.open_cleanup();
        self.cleanup_draft.noise_on = true;
        self.cleanup_draft.noise_db = -22.0;
        self.cleanup_draft.hum_on = true;
        self.cleanup_draft.deess_on = true;
        self.cleanup_expanded = Some(CleanupPass::Noise);
        self.cleanup_divider = 0.44;
        // The snapshot wants the real before/after, so wait for the preview worker (D-18).
        self.settle_render();
    }

    /// A `--scene cleanup-menu` hook: the dock with its Start from menu open, for a snapshot.
    pub fn scene_cleanup_menu(&mut self) {
        if !self.has_take() {
            return;
        }
        self.scene_cleanup();
        self.cleanup_preset_menu = true;
    }

    /// A `--scene cleanup-fine` hook: the dock with the docked Fine-tune sheet open and the
    /// Strength macro at 60% (CLN-14, CLN-21).
    pub fn scene_cleanup_fine(&mut self) {
        if !self.has_take() {
            return;
        }
        self.scene_cleanup();
        self.set_cleanup_strength(0.6);
        self.cleanup_fine_open = true;
        self.settle_render();
    }

    // --- Export (EXP-01..EXP-11) -----------------------------------------------------------

    /// The container the sheet would write: WAV in the chosen encoding, or FLAC.
    fn export_format(&self) -> ExportFormat {
        if self.export_flac {
            ExportFormat::Flac
        } else {
            ExportFormat::Wav(self.export_wav_format)
        }
    }

    /// The full file name, extension included, from the current stem and format.
    fn export_file_name(&self) -> String {
        export_file_name(&self.export_name.text, self.export_format())
    }

    /// The destination file. An empty stem makes the path just the folder (the action is
    /// disabled in that state, so this is only ever displayed).
    fn export_path(&self) -> PathBuf {
        let name = self.export_file_name();
        if name.is_empty() {
            self.export_dir.clone()
        } else {
            self.export_dir.join(name)
        }
    }

    /// Whether the action may start (EXP-03: an empty take or an empty sanitized name disables it;
    /// D-18: a pending render waits, so Export never encodes stale audio).
    fn export_can_start(&self) -> bool {
        self.render_job.is_none()
            && !self.export_is_running()
            && export_enabled(self.has_take(), &self.export_name.text)
    }

    fn export_is_running(&self) -> bool {
        matches!(self.export_phase, ExportPhase::Running(_))
    }

    /// Open the Export sheet with the take's stem selected and WAV 16-bit chosen (EXP-01..04).
    pub fn open_export(&mut self) {
        if !self.has_take() || self.export_is_running() {
            return;
        }
        self.menu_open = false;
        self.fade_menu = false;
        self.silence_menu = false;
        self.editing_marker = None;
        self.cleanup_open = false;
        self.cleanup_applying = false;
        self.export_open = true;
        self.export_phase = ExportPhase::Idle;
        self.export_open_error = None;
        self.export_flac = false;
        self.export_wav_format = WavFormat::Pcm16;
        // Slice 10: a fresh sheet exports the whole take, at the rate nearest the take's own.
        self.export_selection_only = false;
        self.export_sample_rate = closest_export_rate(self.sample_rate.max(44_100));
        // EXP-05 / D-06: Export mirrors Cleanup's loudness target.
        if self.export_loudness.is_none() {
            self.export_loudness = self.applied_cleanup().loudness;
        }
        let mut name = TextEdit::new(default_export_stem(&self.name));
        // Selected on open (EXP-03). Focus is deferred one poll: grabbing it in the same
        // keystroke that opened the sheet lets that keystroke edit the fresh field.
        name.set_selection(0, name.text.len());
        self.export_name = name;
        self.export_focus_pending = true;
    }

    /// Change the shared loudness target from the Export sheet (EXP-05, D-06): updates Export
    /// and mirrors into Cleanup's draft so both sheets stay in sync.
    fn set_export_loudness(&mut self, target: Option<LoudnessTarget>) {
        self.export_loudness = target;
        match target {
            Some(target) => {
                self.cleanup_draft.loudness_on = true;
                self.cleanup_draft.loudness_target = target;
            }
            None => {
                self.cleanup_draft.loudness_on = false;
            }
        }
    }

    /// Point later exports at the folder the native picker returned (EXP-06). The choice lasts
    /// for the session, so the next export starts where this one will write.
    fn set_export_dir(&mut self, dir: PathBuf) {
        self.export_dir = dir;
        self.export_open_error = None;
    }

    /// Close the sheet, unless a worker is still running (EXP-02: Esc cancels only when idle).
    pub fn close_export(&mut self) {
        if self.export_is_running() {
            return;
        }
        self.export_open = false;
        self.export_phase = ExportPhase::Idle;
        self.export_focus_pending = false;
        self.export_open_error = None;
    }

    /// The single close path used by X, Esc and click-outside.
    fn request_export_close(&mut self) {
        self.close_export();
    }

    /// Start the background export. The editor's cached render (`Loaded::rendered`) is handed to
    /// the worker, which only encodes; nothing heavy runs between the press and the first
    /// cancellation check (EXP-09).
    fn request_export_start(&mut self, tx: &mut Tx) {
        if !self.export_can_start() {
            return;
        }
        let file_name = self.export_file_name();
        if file_name.is_empty() {
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&self.export_dir) {
            self.export_phase = ExportPhase::Failed(format!(
                "Could not create {}: {error}",
                self.export_dir.display()
            ));
            return;
        }
        // A killed process cannot clean up after itself; any `.part` left in this folder is a
        // stale half-file from an earlier run (our writers only create `<name>.<ext>.part`).
        remove_stale_parts(&self.export_dir);
        let rendered = match &self.loaded {
            Ok(loaded) => Arc::clone(&loaded.rendered),
            Err(_) => return,
        };
        let export_loudness = self
            .export_loudness
            .filter(|&target| self.applied_cleanup().loudness != Some(target));
        let path = unique_export_path(&self.export_dir, &file_name);
        // Slice 10: the scope only trims when a selection really exists; choosing an empty one
        // would otherwise export nothing.
        let selection = if self.export_selection_only {
            self.selection
                .filter(|selection| !selection.is_empty())
                .map(|selection| (selection.start, selection.end))
        } else {
            None
        };
        let target_rate = self.export_sample_rate;
        self.stop_playback();
        self.export_open_error = None;
        let shared = spawn_export(
            rendered,
            path.clone(),
            self.export_format(),
            export_loudness,
            selection,
            target_rate,
        );
        self.export_phase = ExportPhase::Running(ExportRun {
            shared,
            path,
            started: tx.clock(),
            eta_secs: None,
        });
        tx.wake_after(EXPORT_POLL_INTERVAL);
    }

    /// Refresh the running export's time-left estimate from the wall clock and progress.
    fn update_export_eta(&mut self, now: f64) {
        let ExportPhase::Running(run) = &mut self.export_phase else {
            return;
        };
        let progress = f64::from(run.shared.progress());
        let elapsed = (now - run.started).max(0.0);
        run.eta_secs = (progress > 0.02 && progress < 1.0 && elapsed > 0.0)
            .then(|| (elapsed * (1.0 - progress) / progress).max(0.0));
    }

    /// `Cancel export`: set the worker's flag. The worker removes the `.part` before it ends.
    fn cancel_export(&mut self) {
        if let ExportPhase::Running(run) = &self.export_phase {
            run.shared.request_cancel();
        }
    }

    /// Swap a finished worker's outcome into the sheet. Returns whether the phase changed.
    fn finish_export(&mut self) -> bool {
        let ExportPhase::Running(run) = &self.export_phase else {
            return false;
        };
        if !run.shared.is_finished() {
            return false;
        }
        let path = run.path.clone();
        let outcome = run.shared.take_outcome();
        self.export_phase = match outcome {
            Some(Ok(report)) => {
                let file_name = path
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                ExportPhase::Done(ExportDone {
                    path,
                    file_name,
                    bytes: report.bytes,
                    duration_secs: report.duration_secs,
                })
            }
            Some(Err(ExportFailure::Cancelled)) => ExportPhase::Cancelled,
            Some(Err(ExportFailure::Message(message))) => ExportPhase::Failed(message),
            None => ExportPhase::Failed("The export ended without a result".to_owned()),
        };
        self.export_open_error = None;
        true
    }

    /// `Open folder`: Explorer at the destination (EXP-10).
    fn open_export_folder(&mut self) {
        let dir = match &self.export_phase {
            ExportPhase::Done(done) => done
                .path
                .parent()
                .map_or_else(|| self.export_dir.clone(), Path::to_path_buf),
            _ => self.export_dir.clone(),
        };
        match open_in_explorer(&dir) {
            Ok(()) => self.export_open_error = None,
            Err(message) => self.export_open_error = Some(message),
        }
    }

    /// Stop playback without moving the playhead (EXP-08: the form locks and playback stops).
    fn stop_playback(&mut self) {
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        match &mut loaded.playback {
            Playback::Device(output) => output.pause(),
            Playback::Silent(player) => player.transport_mut().pause(),
            Playback::Unavailable => {}
        }
        self.last_poll = None;
    }

    /// A `--scene export` hook: open the Export sheet on its idle form for a snapshot.
    pub fn scene_export(&mut self) {
        if !self.has_take() {
            return;
        }
        self.open_export();
        self.export_flac = false;
        self.export_wav_format = WavFormat::Pcm16;
        // Wait for any pending edit render so the snapshot's cache and length are settled (D-18).
        self.settle_render();
    }

    /// A `--scene shortcuts` hook: open the `?` keyboard map for a snapshot (S12a).
    pub fn scene_shortcuts(&mut self) {
        self.open_shortcuts();
        // A snapshot should not show a pending selection readout or dimmed waveform states.
        self.monitor_muted = false;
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

    /// Toggle the `Silence` toolbar popover. Without a selection, expand `Truncate silence…`
    /// straight away so the sliders and preview bands are one click deep.
    pub fn toggle_silence_menu(&mut self) {
        if !self.has_take() {
            return;
        }
        if self.silence_menu {
            self.close_silence_menu();
        } else {
            self.fade_menu = false;
            self.menu_open = false;
            self.editing_marker = None;
            self.silence_menu = true;
            self.truncate_expanded = self.selection.is_none();
            if self.truncate_expanded {
                self.recompute_silence_preview();
            }
        }
    }

    /// Close the `Silence` popover and clear its dashed waveform preview.
    /// Open or close the Normalize popover (the `Normalize` button and `N`). It needs a take.
    pub fn toggle_normalize_menu(&mut self) {
        if !self.action_enabled(EditAction::Normalize) {
            return;
        }
        self.normalize_menu = !self.normalize_menu;
        if self.normalize_menu {
            self.fade_menu = false;
            self.speed_menu = false;
            self.menu_open = false;
            self.editing_marker = None;
            self.close_silence_menu();
        }
    }

    /// Set Normalize's peak target from the slider, snapped to its step and kept in range.
    pub fn set_normalize_db(&mut self, db: f32) {
        let snapped = (db / NORMALIZE_STEP_DB).round() * NORMALIZE_STEP_DB;
        self.normalize_db = snapped.clamp(NORMALIZE_MIN_DB, NORMALIZE_MAX_DB);
    }

    pub fn close_silence_menu(&mut self) {
        self.silence_menu = false;
        self.truncate_expanded = false;
        self.silence_preview_ranges.clear();
    }

    /// Expand the `Truncate silence…` controls inside the Silence popover and scan pauses.
    pub fn expand_truncate_silence(&mut self) {
        if !self.has_take() {
            return;
        }
        self.fade_menu = false;
        self.menu_open = false;
        self.editing_marker = None;
        self.silence_menu = true;
        self.truncate_expanded = true;
        self.recompute_silence_preview();
    }

    /// Update Truncate silence parameters and refresh the live preview bands.
    pub fn update_silence_settings(&mut self, settings: SilenceSettings) {
        self.silence_settings = settings;
        self.recompute_silence_preview();
    }

    /// Scan the currently rendered take for removable pauses under `self.silence_settings`.
    fn recompute_silence_preview(&mut self) {
        let Ok(loaded) = &self.loaded else {
            self.silence_preview_ranges.clear();
            return;
        };
        let wav = &loaded.rendered;
        let channels = usize::from(wav.channels.max(1));
        let ranges = if channels == 1 {
            find_removable_silences(&wav.samples, wav.sample_rate, self.silence_settings)
        } else {
            let frames = wav.frames();
            let mut mono = Vec::with_capacity(frames);
            let scale = 1.0 / channels as f32;
            for frame in 0..frames {
                let mut sum = 0.0_f32;
                for ch in 0..channels {
                    sum += wav.samples[frame * channels + ch];
                }
                mono.push(sum * scale);
            }
            find_removable_silences(&mono, wav.sample_rate, self.silence_settings)
        };
        self.silence_preview_ranges = ranges;
    }

    /// Removable pause frame ranges currently previewed on the waveform.
    pub fn silence_preview_ranges(&self) -> &[std::ops::Range<usize>] {
        &self.silence_preview_ranges
    }

    /// Commit every detected removable pause as reverse-ordered `Edit::Delete` entries in a
    /// single undo step via `Project::push_group`, returning the Undo toast copy.
    pub fn apply_truncate_silence(&mut self) -> Option<String> {
        if !self.has_take() {
            return None;
        }
        self.recompute_silence_preview();
        let ranges = std::mem::take(&mut self.silence_preview_ranges);
        self.close_silence_menu();
        if ranges.is_empty() {
            return None;
        }
        let count = ranges.len();
        let removed_frames: usize = ranges.iter().map(|r| r.len()).sum();
        let saved_secs = removed_frames as f64 / f64::from(self.sample_rate.max(1));
        let edits: Vec<Edit> = ranges
            .into_iter()
            .rev()
            .map(|r| Edit::Delete {
                range: Range::new(r.start, r.end),
            })
            .collect();
        self.commit(edits, CLEAR_SELECTION);
        let noun = if count == 1 { "pause" } else { "pauses" };
        Some(format!(
            "Shortened {count} {noun} (\u{2212}{saved_secs:.1} s)"
        ))
    }

    /// Timeline markers sorted by frame position.
    pub fn markers(&self) -> &[Marker] {
        match &self.loaded {
            Ok(loaded) => loaded.project.markers(),
            Err(_) => &[],
        }
    }

    /// Drop a marker at the current playhead (`B` or toolbar `Marker`). Does not require a
    /// waveform re-render; bumps `edit_version` so autosave persists it to `.aura`.
    pub fn drop_marker(&mut self) -> Option<usize> {
        let frame = self.position_frames();
        let Ok(loaded) = &mut self.loaded else {
            return None;
        };
        // A marker already at the playhead is left alone: no duplicate, no undo step.
        let index = loaded.project.add_marker(frame, "")?;
        self.edit_version = self.edit_version.wrapping_add(1);
        Some(index)
    }

    /// Seek to marker `index` and open its inline rename/delete popover on the ruler.
    pub fn open_marker_editor(&mut self, index: usize) {
        let Some((frame, label)) = self
            .markers()
            .get(index)
            .map(|marker| (marker.frame, marker.label.clone()))
        else {
            return;
        };
        self.seek_frames(frame);
        self.fade_menu = false;
        self.silence_menu = false;
        self.menu_open = false;
        self.editing_marker = Some(index);
        let mut edit = TextEdit::new(label);
        edit.set_selection(0, edit.text.len());
        self.marker_label_edit = edit;
        self.marker_focus_pending = true;
    }

    /// Close the marker rename/delete popover without changing the label.
    pub fn close_marker_editor(&mut self) {
        self.editing_marker = None;
        self.marker_focus_pending = false;
        self.marker_label_edit.focused = false;
    }

    /// Save the edited label for the currently open marker popover.
    pub fn commit_marker_rename(&mut self) -> bool {
        let Some(index) = self.editing_marker else {
            return false;
        };
        let next = self.marker_label_edit.text.clone();
        self.close_marker_editor();
        let Ok(loaded) = &mut self.loaded else {
            return false;
        };
        if loaded.project.rename_marker(index, next) {
            self.edit_version = self.edit_version.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Delete the marker currently open in the marker popover.
    pub fn delete_editing_marker(&mut self) -> bool {
        let Some(index) = self.editing_marker else {
            return false;
        };
        self.close_marker_editor();
        let Ok(loaded) = &mut self.loaded else {
            return false;
        };
        if loaded.project.remove_marker(index) {
            self.edit_version = self.edit_version.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Show or hide the Markers panel (EDT-31). Hiding it drops the panel's selection.
    pub fn toggle_marker_panel(&mut self) {
        self.marker_panel = !self.marker_panel;
        if !self.marker_panel {
            self.marker_selected.clear();
            self.marker_anchor = None;
            self.marker_panel_edit.focused = false;
        }
    }

    /// Whether the Markers panel is showing.
    pub fn marker_panel_open(&self) -> bool {
        self.marker_panel
    }

    /// Indices, in the current sorted list, of the markers selected in the panel. A selected
    /// frame whose marker is gone (undo, a ripple delete) is skipped.
    pub fn selected_marker_indices(&self) -> Vec<usize> {
        self.markers()
            .iter()
            .enumerate()
            .filter(|(_, marker)| self.marker_selected.binary_search(&marker.frame).is_ok())
            .map(|(index, _)| index)
            .collect()
    }

    /// Select marker `index` the way a list does: a plain click selects it alone and moves the
    /// playhead there; Ctrl/Cmd toggles it; Shift selects from the last-clicked marker to it.
    pub fn select_marker(&mut self, index: usize, extend: bool, toggle: bool) {
        let frames: Vec<usize> = self.markers().iter().map(|marker| marker.frame).collect();
        let Some(&frame) = frames.get(index) else {
            return;
        };
        let anchor = self
            .marker_anchor
            .and_then(|anchor| frames.iter().position(|found| *found == anchor));
        if extend && let Some(anchor) = anchor {
            let (low, high) = (anchor.min(index), anchor.max(index));
            self.marker_selected = frames[low..=high].to_vec();
        } else if toggle {
            match self.marker_selected.binary_search(&frame) {
                Ok(at) => {
                    self.marker_selected.remove(at);
                }
                Err(at) => self.marker_selected.insert(at, frame),
            }
            self.marker_anchor = Some(frame);
        } else {
            self.marker_selected = vec![frame];
            self.marker_anchor = Some(frame);
            self.seek_frames(frame);
        }
        self.sync_marker_rename();
    }

    /// Double-click on a panel row: select just that marker and put the caret in the rename
    /// field with the whole name highlighted, so typing replaces it and Enter commits.
    pub fn begin_panel_rename(&mut self, index: usize) {
        self.select_marker(index, false, false);
        if self.selected_marker_indices().len() == 1 {
            self.marker_panel_focus_pending = true;
        }
    }

    /// Select every marker, or none when all are already selected.
    pub fn toggle_select_all_markers(&mut self) {
        let frames: Vec<usize> = self.markers().iter().map(|marker| marker.frame).collect();
        if !frames.is_empty() && self.selected_marker_indices().len() == frames.len() {
            self.marker_selected.clear();
            self.marker_anchor = None;
        } else {
            self.marker_anchor = frames.first().copied();
            self.marker_selected = frames;
        }
        self.sync_marker_rename();
    }

    /// Delete every selected marker as one undo step. Returns how many were removed.
    pub fn delete_selected_markers(&mut self) -> usize {
        let indices = self.selected_marker_indices();
        self.marker_selected.clear();
        self.marker_anchor = None;
        self.editing_marker = None;
        let removed = match &mut self.loaded {
            Ok(loaded) => loaded.project.remove_markers(&indices),
            Err(_) => 0,
        };
        if removed > 0 {
            self.edit_version = self.edit_version.wrapping_add(1);
        }
        self.sync_marker_rename();
        removed
    }

    /// Rename the one selected marker to the panel field's text. Returns whether the label
    /// changed.
    pub fn rename_selected_marker(&mut self) -> bool {
        let indices = self.selected_marker_indices();
        let [index] = indices[..] else {
            return false;
        };
        let next = self.marker_panel_edit.text.clone();
        let changed = match &mut self.loaded {
            Ok(loaded) => loaded.project.rename_marker(index, next),
            Err(_) => false,
        };
        if changed {
            self.edit_version = self.edit_version.wrapping_add(1);
        }
        // Show the label as stored: a blank name becomes `Marker N`, a long one is cut.
        self.sync_marker_rename();
        changed
    }

    /// Drop selected frames whose marker is gone and point the rename field at the one selected
    /// marker, or empty it when none or several are selected.
    fn sync_marker_rename(&mut self) {
        let frames: Vec<usize> = self.markers().iter().map(|marker| marker.frame).collect();
        self.marker_selected
            .retain(|frame| frames.binary_search(frame).is_ok());
        let label = match self.selected_marker_indices()[..] {
            [index] => self.markers().get(index).map(|marker| marker.label.clone()),
            _ => None,
        };
        let mut edit = TextEdit::new(label.unwrap_or_default());
        edit.set_selection(0, edit.text.len());
        self.marker_panel_edit = edit;
    }

    /// Jump playhead to the next (`forward == true`, `]`) or previous (`[`) marker.
    pub fn jump_marker(&mut self, forward: bool) -> bool {
        let pos = self.position_frames();
        let playing = self.is_playing();
        let sr = self.sample_rate.max(1) as usize;
        let target = {
            let markers = self.markers();
            if markers.is_empty() {
                return false;
            }
            if forward {
                markers
                    .iter()
                    .find(|marker| marker.frame > pos)
                    .map(|m| m.frame)
            } else {
                // While playing, step past a marker we just crossed within 250 ms.
                let back_tol = if playing { sr / 4 } else { 0 };
                markers
                    .iter()
                    .rfind(|marker| marker.frame.saturating_add(back_tol) < pos)
                    .map(|m| m.frame)
            }
        };
        if let Some(frame) = target {
            self.seek_frames(frame);
            true
        } else {
            false
        }
    }

    /// `(1-based index of the active marker at or before playhead, total markers)` for the
    /// transport bar's `‹ ⚑ i / N ›` indicator.
    pub fn current_marker_position(&self) -> (Option<usize>, usize) {
        let markers = self.markers();
        let total = markers.len();
        if total == 0 {
            return (None, 0);
        }
        let pos = self.position_frames();
        let active = markers
            .iter()
            .rposition(|marker| marker.frame <= pos)
            .map(|i| i + 1);
        (active, total)
    }

    /// Settle view state after undo/redo. Selection and playhead survive, clamped to the take
    /// once its re-render lands (MOD-05: they are not part of the history, D-18).
    fn after_history_change(&mut self) {
        self.sync_marker_rename();
        self.schedule_refresh(AfterEdit::History);
    }

    /// Replace the bottom-left toast (GLB-02: one at a time).
    fn show_toast(&mut self, message: String, until: f64) {
        self.toast = Some(Toast { message, until });
    }

    /// Stop at the selection's out point (EDT-21). Returns whether playback was stopped.
    ///
    /// A selection that is actually looping never stops there: its transport wraps back to
    /// the in point instead (Slice 7, `L`). The test is the loop's real range rather than
    /// the button's lit state, so a stale `loop_enabled` can never let playback run past
    /// the out point.
    fn stop_at_selection_end(&mut self) -> bool {
        if self.active_loop_range().is_some() {
            return false;
        }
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
        // A snapshot taken right after a previous scene edit wants settled audio (D-18).
        self.settle_render();
    }

    /// A `--scene trim` hook: select the EDT-12 demo range, trim, and keep the toast up so a
    /// headless snapshot shows the edited take with its undo notice.
    pub fn scene_trim(&mut self) {
        self.set_scene_selection();
        if let Some(message) = self.trim() {
            self.show_toast(message, f64::INFINITY);
        }
        // The trim's re-render runs on a worker; wait so the snapshot shows the trimmed take.
        self.settle_render();
    }

    /// A `--scene menu` hook: show the `···` overflow over a visible selection.
    pub fn scene_menu(&mut self) {
        self.set_scene_selection();
        self.open_overflow_menu();
        self.fade_menu = false;
    }

    /// A `--scene fade` hook: show the Fade button's menu over a visible selection.
    pub fn scene_fade(&mut self) {
        self.set_scene_selection();
        self.fade_menu = true;
        self.menu_open = false;
    }

    /// A `--scene normalize` hook: the Normalize popover over a selection, set to -6 dBFS.
    pub fn scene_normalize(&mut self) {
        self.set_scene_selection();
        self.normalize_db = -6.0;
        self.normalize_menu = true;
    }

    /// A `--scene markers` hook: the Markers panel with a few markers, two of them selected.
    pub fn scene_markers(&mut self) {
        self.set_scene_selection();
        let rate = self.sample_rate.max(1) as usize;
        if let Ok(loaded) = &mut self.loaded {
            for (secs, label) in [
                (1usize, "Intro"),
                (3, ""),
                (5, "Retake here"),
                (8, ""),
                (11, "Outro"),
            ] {
                loaded.project.add_marker(secs * rate, label);
            }
        }
        self.marker_panel = true;
        let frames: Vec<usize> = self.markers().iter().map(|marker| marker.frame).collect();
        self.marker_selected = vec![frames[1], frames[2]];
        self.marker_anchor = Some(frames[1]);
    }

    /// A `--scene speed` hook: the transport's speed dropdown, open (narrow windows only).
    pub fn scene_speed(&mut self) {
        self.set_scene_selection();
        self.speed_menu = true;
        self.fade_menu = false;
        self.menu_open = false;
    }

    /// A `--scene icons-zoomed` hook: the 4× fade-icon legibility proof.
    pub fn scene_icons_zoomed(&mut self) {
        self.icon_proof = true;
        self.fade_menu = false;
        self.menu_open = false;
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

    /// Read the output meter and fold it into the decaying peak hold (Slice 8).
    ///
    /// Only a live device publishes levels; a silent player or a paused transport
    /// reports silence, so the bar drops to zero and its tick decays away. Returns
    /// whether the bar moved, so one repaint follows the last played frame.
    fn update_output_meter(&mut self, now: f64) -> bool {
        let peak = match self.loaded.as_ref() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) if output.is_playing() => output.take_peak(),
            _ => 0.0,
        };
        let mut moved = (peak - self.output_peak).abs() > 1e-4;
        self.output_peak = peak;
        if peak >= self.output_peak_hold {
            self.output_peak_hold = peak;
            self.output_peak_hold_until = now + OUTPUT_PEAK_HOLD_SECS;
        } else if now > self.output_peak_hold_until {
            let decayed = self.output_peak_hold * OUTPUT_PEAK_DECAY;
            self.output_peak_hold = if decayed < 0.001 { 0.0 } else { decayed };
            moved = true;
        }
        moved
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
    fn toggle(&mut self) {
        if self.is_playing() {
            self.pause_playback();
        } else {
            let start = play_start_frame(self.position_frames(), self.selection);
            if start != self.position_frames() {
                self.seek_frames(start);
            }
            self.start_playback();
        }
    }

    /// Start playback from the current position.
    ///
    /// A window opens the output device on the first Play and routes every later command through
    /// it. When the device cannot open, the playhead stays stopped at the same position and the
    /// real error is shown inline.
    fn start_playback(&mut self) {
        let Ok(loaded) = &mut self.loaded else {
            return;
        };
        let Loaded {
            playback,
            project,
            rendered,
            device_error,
            ..
        } = loaded;
        match playback {
            Playback::Device(output) => {
                output.play();
                *device_error = None;
            }
            Playback::Silent(player) => {
                if self.silent {
                    player.transport_mut().play();
                    self.last_poll = None;
                } else {
                    // Open the device lazily. Move the silent player out so `playback` stays valid.
                    let position = player.transport().position_frames();
                    let Playback::Silent(player) =
                        std::mem::replace(playback, Playback::Unavailable)
                    else {
                        return;
                    };
                    // Slice 10: the chosen output device, or the OS default when none is saved.
                    let opened = match self.selected_output_device_id.as_deref() {
                        Some(device_id) => Output::open_device(player, device_id),
                        None => Output::new(player),
                    };
                    match opened {
                        Ok(mut output) => {
                            // Carry the current monitor state onto the fresh stream (EDT-17). A
                            // retry after a failed open comes through here too, so a muted
                            // monitor stays muted across the error.
                            attach_monitor(self.monitor_muted, &output);
                            // Carry the playback speed too, before the first buffer is pulled,
                            // so the playhead never maps through a stale rate (Slice 7).
                            output.set_playback_rate(self.playback_rate);
                            output.play();
                            *playback = Playback::Device(Box::new(output));
                            *device_error = None;
                        }
                        Err(error) => {
                            // Reuse the render we already hold instead of rendering again (D-18).
                            // The playhead stays stopped where it was and the real error shows.
                            let mut player = Player::from_rendered(project, Arc::clone(rendered));
                            player.transport_mut().seek_frames(position);
                            *playback = Playback::Silent(player);
                            *device_error = Some(error.to_string());
                        }
                    }
                    self.last_poll = None;
                }
            }
            Playback::Unavailable => {}
        }
        // A freshly opened stream (or the silent transport) needs the current loop range.
        self.sync_loop_range();
    }

    /// Pause playback, keeping the position.
    fn pause_playback(&mut self) {
        match self.loaded.as_mut() {
            Ok(Loaded {
                playback: Playback::Device(output),
                ..
            }) => output.pause(),
            Ok(Loaded {
                playback: Playback::Silent(player),
                ..
            }) => {
                player.transport_mut().pause();
                self.last_poll = None;
            }
            _ => {}
        }
    }

    /// Advance silent playback by `elapsed` seconds. Device playback advances in the output
    /// callback instead, so this is a no-op once a device is open.
    ///
    /// The speed multiplier stretches the frames one wall-clock second is worth (Slice 7);
    /// with the loop on, the silent transport wraps at the selection's out point instead of
    /// stopping there.
    fn advance(&mut self, elapsed: f64) {
        let State {
            loaded,
            scratch,
            sample_rate,
            playback_rate,
            loop_enabled,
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
        let mut frames =
            (elapsed * f64::from(*sample_rate) * f64::from(*playback_rate)).round() as usize;
        if let Some(selection) = (*selection).filter(|selection| !selection.is_empty()) {
            let position = player.transport().position_frames();
            if !*loop_enabled {
                frames = if position < selection.end {
                    frames.min(selection.end - position)
                } else {
                    0
                };
            }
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

/// Dropping the Edit screen (window close, leaving the take for a new recording, or replacing
/// it with a reopened project) flushes a pending autosave (MOD-04) and cancels a running export
/// so its worker can remove the `.part`. A force-killed process cannot run this, so the next
/// export removes any stale `.part` before it starts.
impl Drop for State {
    fn drop(&mut self) {
        if let ExportPhase::Running(run) = &self.export_phase {
            run.shared.request_cancel();
        }
        // A download stops with the screen; its worker removes the partial file (D-20).
        if let Some(run) = &self.model_download {
            run.shared.request_cancel();
        }
        // A pending render is cancelled; its worker exits on its own (D-18).
        if let Some(job) = &self.render_job {
            job.shared.request_cancel();
        }
        match &self.loaded {
            Ok(loaded) => self
                .autosave
                .flush(self.edit_version, Some(&loaded.project)),
            Err(_) => self.autosave.flush(self.edit_version, None),
        }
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
    /// Open `path` in another Aura window, leaving this one as it is.
    fn open_in_new_window(&mut self, _path: PathBuf) {}
    /// Choose the appearance (`System / Light / Dark`); the app shell repaints and remembers it.
    fn set_theme(&mut self, _dark: Option<bool>) {}
    /// The appearance currently chosen, or `None` for System, for the `Appearance` switch.
    fn theme_choice(&self) -> Option<bool> {
        None
    }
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
    // Autosave runs on every poll, including while idle and while a cleanup applies (MOD-04).
    let mut changed = state.tick_autosave(now);
    if let Some(wait) = state.autosave_wake(now) {
        tx.wake_after(wait);
    }
    // A speed change is installed by a worker (Slice 7): adopt the landed buffer and keep
    // waking while one is still being prepared, even on a paused take.
    if state.poll_playback_rate() {
        changed = true;
    }
    if state.playback_rate_pending() {
        tx.wake_after(POLL_INTERVAL);
    }
    // D-18: finalize any finished render, then start the preview the open sheet needs. While a
    // job is still running, wake again soon and keep painting rather than blocking on it.
    if state.finalize_render_job() {
        // The apply bumped the edit-list version inside poll; arm its own autosave deadline.
        tx.wake_after(AUTOSAVE_WAKE);
        changed = true;
    }
    if state.poll_cleanup_scan() {
        changed = true;
    }
    if state.cleanup_scan_running() {
        tx.wake_after(RENDER_POLL_INTERVAL);
    }
    state.maybe_start_preview(now);
    if state.cleanup_preview_due.is_some() {
        // A debounced sample is waiting for the controls to settle.
        tx.wake_after(RENDER_POLL_INTERVAL);
    }
    if state.cleanup_audition_is_playing() {
        if state.poll_cleanup_audition() {
            changed = true;
        }
        tx.wake_after(RENDER_POLL_INTERVAL);
    }
    if state.render_job.is_some() {
        tx.wake_after(RENDER_POLL_INTERVAL);
        return true;
    }
    if state.export_focus_pending && state.export_open {
        // Apply the deferred focus now that the sheet has been laid out (see `open_export`).
        state.export_focus_pending = false;
        state.export_name.focused = true;
        changed = true;
    }
    if state.marker_focus_pending && state.editing_marker.is_some() {
        state.marker_focus_pending = false;
        state.marker_label_edit.focused = true;
        changed = true;
    }
    if state.marker_panel_focus_pending {
        state.marker_panel_focus_pending = false;
        if state.marker_panel {
            state.marker_panel_edit.focused = true;
            changed = true;
        }
    }
    if state.export_is_running() {
        if state.finish_export() {
            changed = true;
        } else {
            // Progress lives in an atomic the worker updates; poll it while it runs (EXP-09).
            state.update_export_eta(now);
            tx.wake_after(EXPORT_POLL_INTERVAL);
            changed = true;
        }
    }
    if state.model_download.is_some() {
        if state.finish_model_download() {
            changed = true;
        } else {
            // The download reports real bytes; poll it while it runs (D-20).
            tx.wake_after(MODEL_POLL_INTERVAL);
            changed = true;
        }
    }
    if state.toast.as_ref().is_some_and(|toast| now >= toast.until) {
        state.toast = None;
        changed = true;
    }
    if state.snap_indicator_until.is_some_and(|until| now >= until) {
        state.snap_indicator_until = None;
        changed = true;
    }
    let elapsed = state.last_poll.map_or(0.0, |last| (now - last).max(0.0));
    state.last_poll = Some(now);
    // Slice 8: the OUT meter reads the device's loudest sample even on the frame that
    // pauses, so the bar drops as soon as playback stops.
    if state.update_output_meter(now) {
        changed = true;
    }
    if !state.is_playing() {
        return changed;
    }

    state.advance(elapsed);
    if state.stop_at_selection_end() {
        // Slice 8: the stop pauses here and `poll` returns without a follow-up, so drop
        // the OUT bar to silence now; the hold tick is left to decay as usual.
        state.output_peak = 0.0;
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
    if state.render_job.is_some() {
        tx.wake_after(RENDER_POLL_INTERVAL);
    }
}

/// Whether `event` is the platform command chord on `ch`: Ctrl on Windows, Cmd on macOS. Rune
/// sends it as `Key::Command`; a headless script may instead send `Key::Text` with `ctrl` set.
pub(crate) fn is_command_key(event: &KeyEvent, ch: char) -> bool {
    let command = event.mods.cmd || event.mods.ctrl;
    if !command || event.mods.alt || event.mods.logo {
        return false;
    }
    match &event.key {
        Key::Command(sent) => *sent == ch,
        Key::Text(text) => text.eq_ignore_ascii_case(&ch.to_string()),
        _ => false,
    }
}

/// `Space` toggles playback (EDT-21); `R` asks the shell to return to Record (EDT-23). Editing
/// shortcuts follow the map in 03 § Keyboard.
pub fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    let bare = !event.mods.cmd
        && !event.mods.ctrl
        && !event.mods.alt
        && !event.mods.logo
        && !event.mods.shift;
    // The Export sheet is modal too (EXP-02): Esc closes it only while idle, Enter exports, and
    // canvas shortcuts stay off. Typed keys still reach the name field.
    if state.export_open {
        if matches!(event.key, Key::Escape) && bare {
            if !tx.key_repeat() {
                state.request_export_close();
            }
            return true;
        }
        if matches!(event.key, Key::Enter) && bare {
            if !tx.key_repeat() {
                state.request_export_start(tx);
            }
            return true;
        }
        return !tx.text_focused();
    }
    if state.editing_marker.is_some() {
        if matches!(event.key, Key::Escape) && bare {
            if !tx.key_repeat() {
                state.close_marker_editor();
            }
            return true;
        }
        if matches!(event.key, Key::Enter) && bare {
            if !tx.key_repeat() {
                state.commit_marker_rename();
            }
            return true;
        }
        return !tx.text_focused();
    }
    if tx.text_focused() {
        return false;
    }
    // The Cleanup dock is non-modal (D-28), but its keys win while it is up and every other
    // shortcut stays off, so no edit key can change the take under a pending draft (GLB-01).
    if state.cleanup_open {
        if bare && !tx.key_repeat() {
            match &event.key {
                Key::Escape => state.dismiss_cleanup_layer(),
                Key::Enter => {
                    if !state.cleanup_applying && state.cleanup_can_apply() {
                        state.request_cleanup_apply(tx);
                    }
                }
                Key::Text(typed) if typed == " " => state.toggle_cleanup_preview(tx),
                Key::Text(typed) if typed == "1" => {
                    state.set_cleanup_preview_side(CleanupSide::Original);
                }
                Key::Text(typed) if typed == "2" => {
                    state.set_cleanup_preview_side(CleanupSide::Cleaned);
                }
                Key::Text(typed) if typed == "3" => {
                    state.set_cleanup_preview_side(CleanupSide::Removed);
                }
                Key::Text(typed) if typed == "\\" => state.toggle_cleanup_peek(),
                _ => {}
            }
        }
        return true;
    }
    // The shortcuts sheet is the top layer while it is up (GLB-01): Esc closes it first and no
    // canvas shortcut fires beneath it.
    if state.shortcuts_open {
        if matches!(event.key, Key::Escape) && bare && !tx.key_repeat() {
            state.close_shortcuts();
        }
        return true;
    }
    let no_command = !event.mods.cmd && !event.mods.ctrl && !event.mods.alt && !event.mods.logo;

    // Rune reports Ctrl+letter as `Key::Command` (Ctrl is the platform's command modifier off
    // macOS), so these chords are matched there; a headless script may send `Text` + ctrl.
    if is_command_key(event, 'a') {
        if !tx.key_repeat() {
            state.select_whole_take();
        }
        return true;
    }
    if is_command_key(event, 'e') {
        if !tx.key_repeat() {
            state.open_export();
            // Focus lands on the next poll so this keystroke cannot edit the fresh name field.
            tx.wake_after(Duration::from_millis(16));
        }
        return true;
    }
    if is_command_key(event, 'z') {
        if !tx.key_repeat() {
            if event.mods.shift {
                state.redo_step();
            } else {
                state.undo_step();
            }
            if state.render_job.is_some() {
                tx.wake_after(RENDER_POLL_INTERVAL);
            }
        }
        return true;
    }

    match &event.key {
        Key::Text(typed) if typed == " " && bare => {
            if !tx.key_repeat() {
                state.toggle();
            }
            true
        }
        Key::Text(typed) if typed == " " && event.mods.shift && no_command => {
            if !tx.key_repeat() {
                state.play_preroll();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("l") && bare => {
            if !tx.key_repeat() {
                state.toggle_loop();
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
                state.toggle_normalize_menu();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("c") && no_command => {
            if !tx.key_repeat() {
                state.open_cleanup();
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
        Key::Home if bare => {
            if !tx.key_repeat() {
                state.move_to_start();
            }
            true
        }
        Key::End if bare => {
            if !tx.key_repeat() {
                state.move_to_end();
            }
            true
        }
        Key::Left if no_command => {
            if !tx.key_repeat() {
                state.nudge(false, event.mods.shift);
            }
            true
        }
        Key::Right if no_command => {
            if !tx.key_repeat() {
                state.nudge(true, event.mods.shift);
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("i") && no_command => {
            if !tx.key_repeat() {
                state.set_selection_in();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("o") && no_command => {
            if !tx.key_repeat() {
                state.set_selection_out();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("m") && no_command => {
            if !tx.key_repeat() {
                state.toggle_monitor();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("b") && no_command => {
            if !tx.key_repeat() {
                state.drop_marker();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("k") && no_command => {
            if !tx.key_repeat() && state.has_take() {
                state.toggle_marker_panel();
            }
            true
        }
        Key::Text(typed) if typed == "[" && no_command => {
            if !tx.key_repeat() {
                state.jump_marker(false);
            }
            true
        }
        Key::Text(typed) if typed == "]" && no_command => {
            if !tx.key_repeat() {
                state.jump_marker(true);
            }
            true
        }
        Key::Text(typed) if typed == "?" && no_command => {
            if !tx.key_repeat() {
                state.open_shortcuts();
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
                if state.normalize_menu {
                    state.normalize_menu = false;
                } else if state.speed_menu {
                    state.speed_menu = false;
                } else if state.fade_menu {
                    state.fade_menu = false;
                } else if state.silence_menu {
                    state.close_silence_menu();
                } else if state.menu_open {
                    state.menu_open = false;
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
    let mut leading = vec![
        take_title_element(&state.name, &theme),
        chip(&theme, ChipTone::Neutral, &state.format_label(), false),
    ];
    if let Some(loudness) = state.take_loudness() {
        let tone = if state.applied_cleanup().loudness.is_some() {
            ChipTone::Ready
        } else {
            ChipTone::Neutral
        };
        leading.push(chip(
            &theme,
            tone,
            &format_lufs(loudness.integrated_lufs),
            false,
        ));
    }
    leading.push(chip(&theme, ChipTone::Ready, "On device", true));
    leading.push(autosave_status(&state.autosave, &theme));
    let bar = title_bar_with::<S>(
        &theme,
        cx.is_maximized(),
        leading,
        vec![
            markers_toggle::<S>(&theme, state),
            overflow_button::<S>(&theme),
        ],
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
    if state.fade_menu {
        root = root
            .child(fade_scrim::<S>(&theme))
            .child(fade_popover::<S>(state, &theme));
    }
    if state.normalize_menu {
        root = root
            .child(normalize_scrim::<S>(&theme))
            .child(normalize_popover::<S>(state, &theme));
    }
    if state.speed_menu && compact_chrome(cx.window_size().0) {
        root = root
            .child(speed_scrim::<S>(&theme))
            .child(speed_popover::<S>(state, &theme));
    }
    if state.silence_menu {
        root = root
            .child(silence_scrim::<S>(&theme))
            .child(silence_popover::<S>(state, &theme));
    }
    if let Some(index) = state.editing_marker {
        root = root
            .child(marker_scrim::<S>(&theme))
            .child(marker_popover::<S>(state, &theme, index));
    }
    if state.menu_open {
        root = root
            .child(menu_scrim::<S>(&theme))
            .child(overflow_menu::<S>(state, &theme, shell.theme_choice()));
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
    // The dock itself is part of the screen body (D-28); only its preset menu floats above.
    if state.cleanup_open && state.cleanup_preset_menu {
        root = root
            .child(cleanup_preset_scrim::<S>(&theme))
            .child(cleanup_preset_popover::<S>(state, &theme));
    }
    if state.cleanup_open
        && let Some((index, spots)) = &state.cleanup_pin_menu
    {
        root = root
            .child(cleanup_pin_scrim::<S>(&theme))
            .child(cleanup_pin_popover::<S>(&theme, *index, spots));
    }
    if state.export_open {
        root = root
            .child(export_scrim())
            .child(export_layer::<S>(state, &theme, cx.window_size()));
    }
    if state.shortcuts_shown() {
        root = root
            .child(shortcuts_scrim())
            .child(shortcuts_layer::<S>(&theme));
    }
    if state.icon_proof {
        root = root
            .child(icon_proof_scrim())
            .child(icon_proof_layer(&theme));
    }
    root
}

/// The dim under the 4× fade-icon proof.
fn icon_proof_scrim() -> El {
    el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(Color::BLACK.alpha(0.08))
}

/// The faded-icon proof card: both chevrons at 16 pt and at 4× (64 pt), so the small size can
/// be checked against the enlarged one (debug scene `--scene icons-zoomed`).
fn icon_proof_layer(t: &Theme) -> El {
    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            col()
                .w(600.0)
                .padding(space::LG)
                .gap(space::MD)
                .radius(radius::LG)
                .fill(t.surface)
                .border(1.0, t.hairline)
                .box_shadow(Shadow {
                    y: 12.0,
                    blur: 32.0,
                    color: t.shadow,
                    ..Shadow::default()
                })
                .role("dialog")
                .label("Fade icon proof")
                .child(
                    text("Fade icons · 16 px beside 4×")
                        .nowrap()
                        .font(t.ui(22.0, 600.0))
                        .color(t.text),
                )
                .child(icon_proof_row(t, 1.0, "16 px"))
                .child(el().w_full().h(1.0).fill(t.hairline))
                .child(icon_proof_row(t, 4.0, "4× · 64 px")),
        )
}

/// One proof row: fade in and fade out at `factor`, with the size caption on the right.
fn icon_proof_row(t: &Theme, factor: f32, caption: &str) -> El {
    let sample = |glyph: Glyph, label: &str| {
        col()
            .items_center()
            .gap(space::SM)
            .child(icon_at(glyph, t.text, factor))
            .child(
                text(label.to_owned())
                    .nowrap()
                    .font(t.mono(12.0, 500.0))
                    .color(t.text_muted),
            )
    };
    row()
        .w_full()
        .gap(space::XL)
        .items_center()
        .justify_center()
        .child(sample(Glyph::FadeIn, "Fade in"))
        .child(sample(Glyph::FadeOut, "Fade out"))
        .child(
            text(caption.to_owned())
                .nowrap()
                .grow(0.0)
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        )
}

/// The bottom-left edit toast: its Undo action is a real button that undoes the action that
/// raised it; the message itself is inert (GLB-02).
fn toast_notice<S: Host>(t: &Theme, message: &str) -> El {
    toast_action(
        t,
        message,
        "Undo",
        Glyph::Undo,
        Some("Ctrl+Z"),
        |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.undo_step();
            }
        },
    )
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
        state.monitor_muted,
    );
    let wave = memo("waveform", take_version, || {
        let wave = canvas(waveform_shape(
            peaks, view, width, height, t.waveform, t.hairline,
        ))
        .key("waveform")
        .w_full()
        .h_full();
        // EDT-17: a muted monitor dims the waveform to 40%; playback and export are untouched.
        if state.monitor_muted {
            wave.opacity(0.4)
        } else {
            wave
        }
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
                selection_edges.push(("selection-in", x0, true));
                selection_edges.push(("selection-out", x1, false));
            }
        }
    }

    lane = lane.child(wave);

    // The dock's sample region and its divider sit on the take (CLN-09, D-28).
    if state.cleanup_open {
        if let Some(band) = cleanup_sample_band(state, t, view, width, height) {
            lane = lane.child(band);
        }
        if let Some(divider) = cleanup_lane_divider::<S>(state, t, view, width, height) {
            lane = lane.child(divider);
        }
        if state.cleanup_peek_from.is_some() {
            lane = lane.child(cleanup_peek_pill(t, width, height));
        }
        // CLN-22: where the scan found trouble. Display only, and only while the dock is open.
        if let Some(findings) = state.cleanup_findings() {
            let (window_w, window_h) = cx.window_size();
            let layout = DockLayout::for_window(window_w, window_h);
            lane = lane.child(cleanup_issue_band(t, findings, view, width));
            let dots = pins_are_dots(layout.tall, state.cleanup_fine_open, width);
            let clusters = layout_pins(
                &pin_spots(findings),
                view.start_secs,
                view.end_secs,
                width,
                dots,
            );
            for (index, cluster) in clusters.iter().enumerate() {
                lane = lane.child(cleanup_pin::<S>(t, index, cluster, width));
            }
        }
    }

    // Truncate Silence dashed preview bands while its controls are open.
    if state.silence_menu && state.truncate_expanded && !state.silence_preview_ranges.is_empty() {
        let rate = f64::from(state.sample_rate.max(1));
        let mut preview = Shape::new();
        for range in &state.silence_preview_ranges {
            let start = range.start as f64 / rate;
            let end = range.end as f64 / rate;
            if end < view.start_secs || start > view.end_secs {
                continue;
            }
            let x0 = view.time_to_x(start, width).clamp(0.0, width);
            let x1 = view.time_to_x(end, width).clamp(0.0, width);
            if x1 > x0 {
                preview = preview.rect([x0, 0.0, x1 - x0, height], t.warning_tint);
                // Vertical dashed edges at x0 and x1.
                let mut y = 2.0_f32;
                while y < height {
                    let dash_h = 5.0_f32.min(height - y);
                    preview = preview.rect([x0, y, 1.0, dash_h], t.warning.alpha(0.85));
                    preview =
                        preview.rect([(x1 - 1.0).max(x0), y, 1.0, dash_h], t.warning.alpha(0.85));
                    y += 9.0;
                }
            }
        }
        lane = lane.child(
            canvas(preview)
                .key("silence-preview")
                .w_full()
                .h_full()
                .absolute(0.0, 0.0)
                .inert(),
        );
    }

    // Subtle vertical hairlines for timeline markers across the waveform.
    let markers = state.markers();
    if !markers.is_empty() {
        let rate = f64::from(state.sample_rate.max(1));
        for (index, marker) in markers.iter().enumerate() {
            let secs = marker.frame as f64 / rate;
            if secs < view.start_secs || secs > view.end_secs {
                continue;
            }
            let x = view
                .time_to_x(secs, width)
                .clamp(0.0, (width - 1.0).max(0.0));
            let active = state.editing_marker == Some(index)
                || state.marker_selected.contains(&marker.frame);
            lane = lane.child(
                el().key(format!("marker-line-{}", marker.frame))
                    .w(1.0)
                    .h_full()
                    .absolute(x, 0.0)
                    .fill(if active {
                        t.signal.alpha(0.85)
                    } else {
                        t.warning.alpha(0.55)
                    })
                    .inert(),
            );
        }
    }

    for (key, edge_x, is_start) in selection_edges {
        // A 12 pt hit target centred on the edge (held inside the lane at its ends), with the
        // 1.5 pt signal line at the true edge and a round grab handle at the vertical centre.
        const EDGE_HIT: f32 = 12.0;
        const EDGE_PILL_H: f32 = 24.0;
        let target_x = (edge_x - EDGE_HIT * 0.5).clamp(0.0, (width - EDGE_HIT).max(0.0));
        let line_x = (edge_x - 0.75 - target_x).clamp(0.0, EDGE_HIT - 1.5);
        let pill_x = (line_x + 0.75 - 4.5).clamp(0.0, EDGE_HIT - 9.0);
        let pill_y = (height - EDGE_PILL_H).max(0.0) * 0.5;
        lane = lane.child(
            el().key(key)
                .w(EDGE_HIT)
                .h_full()
                .absolute(target_x, 0.0)
                .cursor(Cursor::ResizeEw)
                .help(if is_start {
                    "Drag the selection in point (snaps to a zero crossing)"
                } else {
                    "Drag the selection out point (snaps to a zero crossing)"
                })
                .child(
                    el().w(1.5)
                        .h_full()
                        .absolute(line_x, 0.0)
                        .fill(t.signal)
                        .inert(),
                )
                .child(
                    el().size(9.0, EDGE_PILL_H)
                        .radius(3.0)
                        .absolute(pill_x, pill_y)
                        .fill(t.signal)
                        .border(1.5, t.surface)
                        .inert(),
                )
                .on_drag(move |s: &mut S, d, tx| {
                    let Some(state) = s.edit_state_mut() else {
                        return;
                    };
                    match d.phase {
                        Phase::Down => state.begin_edge_drag(is_start),
                        Phase::Move => {
                            // `d.x` is the pointer inside this hit target, so anchoring on the
                            // target (not the edge, which moves with the tree) follows the
                            // pointer exactly, like the playhead triangle.
                            let x = (target_x + d.x).clamp(0.0, width);
                            let frame = frame_at_time(
                                view.x_to_time(x, width),
                                state.sample_rate,
                                total_frames,
                            );
                            state.update_edge_drag(frame);
                        }
                        Phase::Up => {
                            if state.finish_edge_drag(d.cancelled(), tx.clock()) {
                                tx.wake_after(Duration::from_secs_f64(SNAP_INDICATOR_SECS));
                            }
                        }
                    }
                }),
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
    lane = lane.on_drag(move |s: &mut S, d, tx| {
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
                    state.finish_selection(true, frame_at(d.start_x), tx.clock());
                } else {
                    state.drag_selection_to(frame_at(d.x));
                    if state.finish_selection(false, 0, tx.clock()) {
                        tx.wake_after(Duration::from_secs_f64(SNAP_INDICATOR_SECS));
                    }
                }
            }
        }
    });
    // Slice 6: Ctrl/Cmd + wheel zooms around the pointer, Shift + wheel (or a horizontal
    // trackpad scroll) pans a zoomed-in viewport. Anything else is left to the scroll views.
    lane = lane.on_wheel(move |s: &mut S, e, tx| {
        let Some(state) = s.edit_state_mut() else {
            return false;
        };
        if e.mods.ctrl || e.mods.cmd {
            if e.dy == 0.0 {
                return false;
            }
            let fraction = f64::from((e.x / width.max(1.0)).clamp(0.0, 1.0));
            let anchor = view.x_to_time(e.x, width);
            // Rune's wheel deltas follow browser convention: a positive `dy` is the wheel turned
            // away from the user, which zooms in.
            state.zoom_at_time(e.dy > 0.0, anchor, fraction);
            tx.live_only();
            return true;
        }
        if state.zoom_percent > 100.0 + 1e-9 {
            let px_delta = if e.dx.abs() > 0.01 {
                e.dx
            } else if e.mods.shift {
                e.dy
            } else {
                0.0
            };
            if px_delta != 0.0 {
                let delta_secs =
                    (f64::from(px_delta) / f64::from(width.max(1.0))) * view.span() * 1.5;
                // Wheel deltas move content, so a positive delta scrolls the content right and
                // reveals earlier time: pan the window the opposite way.
                state.pan_by_secs(-delta_secs);
                tx.live_only();
                return true;
            }
        }
        false
    });

    let mut body = col().w_full().grow(1.0).fill(t.canvas).child({
        // The toolbar's edits would change the take under a pending draft, so it rests
        // while the dock is up; the timeline below stays live (D-28).
        let bar = toolbar::<S>(state, t, cx.window_size().0);
        if state.cleanup_open { bar.inert() } else { bar }
    });
    if let Some(label) = state.processing_label() {
        // D-18: the render runs on a worker; the screen says so and keeps painting.
        body = body
            .child(
                row()
                    .w_full()
                    .h(20.0)
                    .px(space::LG)
                    .role("status")
                    .label(label)
                    .child(
                        text(label)
                            .nowrap()
                            .font(t.mono(12.0, 500.0))
                            .color(t.text_muted),
                    ),
            )
            .child(export_progress_bar(t, 0.4));
    }
    if let Some(message) = state.notice() {
        body = body.child(load_notice_row(t, message));
    }
    if let Some(message) = state.device_error() {
        body = body.child(device_error_row::<S>(t, message));
    }
    if let Some(message) = state.autosave.error() {
        body = body.child(autosave_error_row::<S>(t, message));
    }

    let ruler_row = ruler_with_markers::<S>(state, t, ruler, view, width);

    let mut timeline = col().w_full().grow(1.0).px(space::LG);
    // Slice 6: the zoomed overview strip appears only once the view is narrower than the take.
    if state.zoom_percent > 100.0 + 1e-9 && state.duration_secs > 0.0 {
        timeline = timeline.child(minimap_strip::<S>(state, t, peaks, width).mb(space::SM));
    }
    let timeline = timeline.child(ruler_row).child(lane);
    if !state.cleanup_open {
        let transport = transport_bar::<S>(state, t, cx.window_size().0);
        if !state.marker_panel {
            return body.child(timeline).child(transport);
        }
        // The Markers panel sits beside the lane, never over it (EDT-31).
        let stage = row()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(timeline.min_w(0.0))
            .child(marker_panel::<S>(state, t));
        return body.child(stage).child(transport);
    }

    // The Cleanup dock (D-28): the timeline keeps the remaining height and stays live; the
    // docked Fine-tune sheet sits beside it, never over it, and the dock spans the full width
    // under both. The layout is a pure function of the window size, so a resize loses nothing.
    let (window_w, window_h) = cx.window_size();
    let layout = DockLayout::for_window(window_w, window_h);
    let mut stage = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(timeline.min_w(0.0));
    if state.marker_panel {
        stage = stage.child(marker_panel::<S>(state, t));
    }
    if state.cleanup_fine_open {
        stage = stage.child(cleanup_fine_sheet::<S>(state, t));
    }
    body.child(stage)
        .child(cleanup_dock::<S>(state, t, layout))
        .child(transport_bar::<S>(state, t, window_w))
}

/// The zoomed overview strip above the ruler (Slice 6): the whole take in miniature, the
/// selection echoed on it, and the visible window as a draggable thumb that pans the viewport.
fn minimap_strip<S: Host>(state: &State, t: &Theme, peaks: &Peaks, width: f32) -> El {
    const MINIMAP_HEIGHT: f32 = 24.0;
    const THUMB_INSET: f32 = 2.0;
    let minimap_w = width.max(1.0);
    let duration = state.duration_secs;
    let full = View::full(duration);
    let mut strip = el()
        .key("edit-minimap")
        .w_full()
        .h(MINIMAP_HEIGHT)
        .radius(radius::SM)
        .clip_rounded(radius::SM)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .help("Drag to pan the zoomed viewport")
        .on_drag(move |s: &mut S, d, _tx| {
            if !matches!(d.phase, Phase::Down | Phase::Move) {
                return;
            }
            let Some(state) = s.edit_state_mut() else {
                return;
            };
            let center = f64::from(d.x.clamp(0.0, minimap_w)) / f64::from(minimap_w) * duration;
            state.pan_to_center_secs(center);
        });

    let wave = memo(
        "edit-minimap-wave",
        (
            minimap_w.to_bits(),
            t.dark,
            state.sample_rate,
            duration.to_bits(),
            state.take_version,
            state.path.as_os_str(),
        ),
        || {
            canvas(waveform_shape_for_view(
                state.sample_rate,
                state.take_frames(),
                full,
                minimap_w,
                MINIMAP_HEIGHT,
                t.text_muted.alpha(0.55),
                t.clear(),
                |start, end, columns| peaks.columns(start, end, columns),
            ))
            .w_full()
            .h_full()
            .inert()
        },
    );
    strip = strip.child(wave);

    if let Some(selection) = state.selection
        && !selection.is_empty()
        && duration > 0.0
    {
        let start = selection.start as f64 / f64::from(state.sample_rate.max(1));
        let end = selection.end as f64 / f64::from(state.sample_rate.max(1));
        let x = full.time_to_x(start, minimap_w);
        let x1 = full.time_to_x(end, minimap_w);
        strip = strip.child(
            el().key("edit-minimap-selection")
                .w((x1 - x).max(1.0))
                .h_full()
                .absolute(x, 0.0)
                .fill(t.selection_tint)
                .inert(),
        );
    }

    let view = state.current_view();
    let thumb_x = full.time_to_x(view.start_secs, minimap_w);
    let thumb_w = (full.time_to_x(view.end_secs, minimap_w) - thumb_x)
        .max(16.0)
        .min(minimap_w);
    strip.child(
        el().key("edit-minimap-thumb")
            .size(thumb_w, (MINIMAP_HEIGHT - THUMB_INSET * 2.0).max(0.0))
            .radius(4.0)
            .absolute(
                thumb_x.clamp(0.0, (minimap_w - thumb_w).max(0.0)),
                THUMB_INSET,
            )
            .border(1.5, t.text)
            .fill(t.text.alpha(0.06))
            .inert(),
    )
}

/// Layer clickable marker pins on top of the memoized ruler strip.
fn ruler_with_markers<S: Host>(state: &State, t: &Theme, ruler: El, view: View, width: f32) -> El {
    let markers = state.markers();
    if markers.is_empty() {
        return ruler;
    }
    let rate = f64::from(state.sample_rate.max(1));
    let mut rail = el().w_full().h(RULER_HEIGHT).child(ruler);
    for (index, marker) in markers.iter().enumerate() {
        let secs = marker.frame as f64 / rate;
        if secs < view.start_secs || secs > view.end_secs {
            continue;
        }
        let x = view
            .time_to_x(secs, width)
            .clamp(0.0, (width - 14.0).max(0.0));
        let active =
            state.editing_marker == Some(index) || state.marker_selected.contains(&marker.frame);
        let pin_color = if active { t.signal } else { t.warning };
        let flag = Shape::new()
            .rect([0.0, 2.0, 1.5, 16.0], pin_color)
            .fill(vec![[1.5, 2.0], [11.5, 6.0], [1.5, 10.0]], pin_color);
        let pin = el()
            // Keyed by frame, not list index: a marker added earlier in the take shifts every
            // later index, and an index key makes Rune glide the old pin toward the new spot.
            .key(format!("marker-pin-{}", marker.frame))
            .size(16.0, RULER_HEIGHT)
            .absolute(x, 0.0)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(format!("Marker: {}", marker.label))
            .help(format!("{} — click to rename or delete", marker.label))
            .child(canvas(flag).size(14.0, 18.0).absolute(0.0, 4.0))
            .on_press_tx(move |s: &mut S, tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.open_marker_editor(index);
                    tx.wake_after(Duration::from_millis(16));
                }
            });
        rail = rail.child(pin);
    }
    rail
}

/// The toolbar's primary action: always `Export audio →`, at the bar's 32 pt control height. It
/// no longer swaps to cleanup, which has its own button (EDT-15, EXP-01).
fn primary_action<S: Host>(state: &State, t: &Theme) -> El {
    let mut button = button_primary_toolbar(t, "Export audio →", !state.has_take())
        .key("primary-action")
        .help("Export the rendered edit list")
        .help_keys(["Ctrl+E"]);
    if state.has_take() {
        button = button.on_press_tx(|s: &mut S, tx| {
            if let Some(state) = s.edit_state_mut() {
                state.open_export();
                tx.wake_after(Duration::from_millis(16));
            }
        });
    }
    button
}

/// The `Clean up audio` toolbar button (EDT-15): opens the Cleanup sheet before and after the
/// first apply, so the applied settings stay reachable (CLN-11).
fn cleanup_action<S: Host>(state: &State, t: &Theme, compact: bool) -> El {
    let enabled = state.has_take();
    let mut button = toolbar_button(t, compact, Glyph::Cleanup, "Clean up audio", !enabled)
        .key("toolbar-cleanup")
        .help("Clean up audio")
        .help_keys(["C"]);
    if enabled {
        button = button.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.open_cleanup();
            }
        });
    }
    button
}

/// The Markers panel's toggle in the title bar, beside `···`: a flag, tinted while the panel is
/// open, with the marker count in its tooltip (EDT-31).
fn markers_toggle<S: Host>(t: &Theme, state: &State) -> El {
    let count = state.markers().len();
    let open = state.marker_panel_open();
    let mut button = button_icon(
        t,
        Glyph::Marker,
        if open { "Hide markers" } else { "Show markers" },
        None,
        !state.has_take(),
    )
    .key("edit-markers")
    .help(format!("Markers ({count})"))
    .help_keys(["K"]);
    if open {
        button = button.fill(t.selection_tint).border(1.0, t.signal);
    }
    button.on_press(|s: &mut S| {
        if let Some(state) = s.edit_state_mut() {
            state.toggle_marker_panel();
        }
    })
}

/// The Markers panel (EDT-31): every marker in time order, selectable one by one, by range
/// (Shift) or by toggle (Ctrl/Cmd), with delete for the whole selection and rename for the one
/// selected marker. A plain click also moves the playhead to the marker.
fn marker_panel<S: Host>(state: &State, t: &Theme) -> El {
    let selected = state.selected_marker_indices();
    let markers = state.markers();
    let total = markers.len();
    let rate = f64::from(state.sample_rate.max(1));

    let header = row()
        .w_full()
        .h(32.0)
        .items_center()
        .gap(space::SM)
        .child(
            text("Markers")
                .nowrap()
                .font(t.ui(16.0, 600.0))
                .color(t.text),
        )
        .child(
            text(total.to_string())
                .key("marker-count")
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        )
        .child(el().grow(1.0))
        .child(
            button_icon(t, Glyph::Close, "Hide markers", None, false)
                .key("marker-panel-close")
                .on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.toggle_marker_panel();
                    }
                }),
        );

    let all_selected = total > 0 && selected.len() == total;
    let actions = row()
        .w_full()
        .items_center()
        .gap(space::SM)
        .child(
            button_quiet(
                t,
                if all_selected {
                    "Select none"
                } else {
                    "Select all"
                },
                total == 0,
            )
            .key("marker-select-all")
            .on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.toggle_select_all_markers();
                }
            }),
        )
        .child(el().grow(1.0))
        .child(
            toolbar_button(
                t,
                false,
                Glyph::Delete,
                &if selected.len() > 1 {
                    format!("Delete {}", selected.len())
                } else {
                    "Delete".to_owned()
                },
                selected.is_empty(),
            )
            .key("marker-delete-selected")
            .help("Delete the selected markers")
            .on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.delete_selected_markers();
                }
            }),
        );

    let mut list = col().w_full().gap(2.0);
    if markers.is_empty() {
        list = list.child(
            text("No markers yet. Press B to drop one at the playhead.")
                .font(t.ui(13.0, 400.0))
                .color(t.text_muted),
        );
    }
    for (index, marker) in markers.iter().enumerate() {
        let on = selected.contains(&index);
        let time = format_timecode(marker.frame as f64 / rate);
        let mark = if on {
            el().size(16.0, 16.0)
                .radius(4.0)
                .fill(t.text)
                .center()
                .child(icon(Glyph::Check, t.canvas))
        } else {
            el().size(16.0, 16.0).radius(4.0).border(1.0, t.text_muted)
        };
        list = list.child(
            row()
                .key(format!("marker-row-{}", marker.frame))
                .h(36.0)
                .w_full()
                .px(space::SM)
                .gap(space::SM)
                .items_center()
                .radius(radius::SM)
                .fill(if on {
                    t.selection_tint
                } else {
                    t.surface.alpha(0.0)
                })
                .role("button")
                .label(format!("{} at {time}", marker.label))
                .hover_fill(if on {
                    t.selection_tint
                } else {
                    t.surface_subtle
                })
                .press_fill(t.neutral_90)
                .hover_motion(MOTION, MOTION)
                .press_motion(MOTION, MOTION)
                .focusable(true)
                .focus_ring(2.0, 2.0, t.text)
                .child(mark)
                .child(
                    text(time)
                        .nowrap()
                        .font(t.mono(12.0, 500.0))
                        .color(t.text_muted),
                )
                .child(
                    row().grow(1.0).min_w(0.0).child(
                        text(marker.label.clone())
                            .nowrap()
                            .truncate()
                            .font(t.ui(14.0, 500.0))
                            .color(t.text),
                    ),
                )
                .on_press_tx(move |s: &mut S, tx| {
                    let mods = tx.mods();
                    if let Some(state) = s.edit_state_mut() {
                        state.select_marker(index, mods.shift, mods.ctrl || mods.cmd);
                    }
                })
                .on_double_press(move |s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.begin_panel_rename(index);
                    }
                }),
        );
    }

    let rename = if selected.len() == 1 {
        let field = input_field::<S>(
            t,
            &state.marker_panel_edit,
            "Rename marker",
            "Marker name",
            None,
            false,
            |s: &mut S| {
                let state = s
                    .edit_state_mut()
                    .expect("the Markers panel owns its rename field");
                &mut state.marker_panel_edit
            },
        )
        .key("marker-rename-input")
        .w_full()
        .on_input_key(|s: &mut S, event: &KeyEvent, _| {
            if matches!(event.key, Key::Enter) {
                if let Some(state) = s.edit_state_mut() {
                    state.rename_selected_marker();
                }
                true
            } else {
                false
            }
        });
        col().w_full().gap(space::SM).child(field).child(
            row().w_full().justify_end().child(
                button_secondary(t, "Rename", false)
                    .key("marker-rename")
                    .on_press(|s: &mut S| {
                        if let Some(state) = s.edit_state_mut() {
                            state.rename_selected_marker();
                        }
                    }),
            ),
        )
    } else {
        col().w_full().child(
            text(if selected.is_empty() {
                "Double-click a marker to rename it."
            } else {
                "Select one marker to rename it."
            })
            .font(t.ui(13.0, 400.0))
            .color(t.text_muted),
        )
    };

    col()
        .key("marker-panel")
        .w(MARKER_PANEL_WIDTH)
        .h_full()
        .padding(space::MD)
        .gap(space::SM)
        .fill(t.surface)
        .border_sides([0.0, 0.0, 0.0, 1.0], t.hairline)
        .role("region")
        .label("Markers")
        .child(header)
        .child(actions)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(list),
        )
        .child(rename)
}

/// The overflow control in the title bar: `···`, before the caption buttons.
fn overflow_button<S: Host>(t: &Theme) -> El {
    button_icon(t, Glyph::More, "More actions", None, false)
        .key("edit-overflow")
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.open_overflow_menu();
            }
        })
}

/// The take's title in ink: the file stem title-cased, with `.aura` as its project name.
fn take_title_element(name: &str, t: &Theme) -> El {
    text(take_title(name))
        .nowrap()
        .font(t.ui(14.0, 500.0))
        .color(t.text)
}

/// `Podcast intro — Take 01.aura` from `podcast-intro—take-01.wav`: sentence case per clause,
/// words split on `-`, `_` and spaces; an em dash separates clauses (the first word of each is
/// capitalised, as the take label after the dash is a name); `.aura` names the project.
pub fn take_title(file_name: &str) -> String {
    // An import keeps its original file name (IMP-02), so the audio extensions a source can
    // carry are stripped too; the title always names the project.
    let stem = [".wav", ".WAV", ".flac", ".FLAC", ".mp3", ".MP3", ".aura"]
        .iter()
        .find_map(|extension| file_name.strip_suffix(extension))
        .unwrap_or(file_name);

    let mut title = String::new();
    for clause in stem.split(['—', '–']) {
        let mut cased = String::new();
        let mut first_word = true;
        for raw in clause.split(|c: char| c == '-' || c == '_' || c.is_whitespace()) {
            if raw.is_empty() {
                continue;
            }
            if !cased.is_empty() {
                cased.push(' ');
            }
            let word = raw.to_lowercase();
            if first_word {
                let mut chars = word.chars();
                if let Some(first) = chars.next() {
                    cased.extend(first.to_uppercase());
                    cased.push_str(chars.as_str());
                }
                first_word = false;
            } else {
                cased.push_str(&word);
            }
        }
        if cased.is_empty() {
            continue;
        }
        if !title.is_empty() {
            title.push_str(" — ");
        }
        title.push_str(&cased);
    }
    format!("{}.aura", title.trim())
}

/// The toolbar's items, in order, at any width: the five edit verbs, the hairline before the
/// readout, the selection readout while one exists, the flexible spacer, and the two take-level
/// actions (cleanup and export) on the right, with the zoom controls just before them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarItem {
    Trim,
    Fade,
    Normalize,
    Delete,
    Silence,
    Marker,
    Divider,
    Readout,
    Spacer,
    Zoom,
    Cleanup,
    Primary,
}

pub fn toolbar_items(state: &State) -> Vec<ToolbarItem> {
    let mut items = vec![
        ToolbarItem::Trim,
        ToolbarItem::Fade,
        ToolbarItem::Normalize,
        ToolbarItem::Delete,
        ToolbarItem::Silence,
        ToolbarItem::Marker,
        ToolbarItem::Divider,
    ];
    if state.selection_readout().is_some() {
        items.push(ToolbarItem::Readout);
    }
    items.push(ToolbarItem::Spacer);
    items.push(ToolbarItem::Zoom);
    items.push(ToolbarItem::Cleanup);
    items.push(ToolbarItem::Primary);
    items
}

/// Which form of the selection readout a window `width` gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadoutForm {
    /// `Sel 0:08.4 – 0:24.6 (16.2 s)`; the reference's readout for a wide bar.
    Full,
    /// `Sel 0:08.4–0:24.6 (16.2 s)`; the same values without the dash spacing, so the five verbs
    /// and the primary action keep their full size on a narrow bar.
    Compact,
}

/// At or below this window width the selection readout uses [`ReadoutForm::Compact`]. Buttons
/// never shrink or drop; only the readout changes form.
pub(crate) const COMPACT_READOUT_AT: f32 = 1_400.0;
/// The readout's widest allowed box, in both forms; it truncates before it can push a button.
const READOUT_MAX_WIDTH: f32 = 360.0;

/// At or below this window width the chrome shows icons instead of words: the toolbar verbs and
/// `Clean up audio` lose their labels, the transport's `Loop` becomes a glyph and the speed ladder
/// becomes a dropdown. `Export audio →` always keeps its label. Above it every control is
/// labelled, as in the reference.
pub(crate) const COMPACT_CHROME_AT: f32 = 1_340.0;

/// Whether a window `width` gets the icon-only chrome. Pure, so the boundary is testable.
pub fn compact_chrome(width: f32) -> bool {
    width <= COMPACT_CHROME_AT
}

/// A toolbar verb: labelled on a wide window, a 32 pt icon square on a narrow one.
fn toolbar_button(t: &Theme, compact: bool, glyph: Glyph, label: &str, disabled: bool) -> El {
    if compact {
        button_toolbar_icon(t, glyph, label, disabled)
    } else {
        button_toolbar(t, glyph, label, disabled)
    }
}

/// The readout form for a window `width`. Pure, so the boundary is testable without a view.
pub fn readout_form(width: f32) -> ReadoutForm {
    if width <= COMPACT_READOUT_AT {
        ReadoutForm::Compact
    } else {
        ReadoutForm::Full
    }
}

/// What the toolbar shows for the selection at `width`: its text, form and width cap.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolbarReadout {
    pub text: String,
    pub form: ReadoutForm,
    pub max_width: f32,
}

/// The toolbar readout at `width` for a selection `bounds` in seconds, or `None` without one.
/// Pure: the view and the boundary tests call the same function.
pub fn toolbar_readout(
    width: f32,
    bounds: Option<(f64, f64)>,
    zoom_percent: f64,
) -> Option<ToolbarReadout> {
    let (start, end) = bounds?;
    let form = readout_form(width);
    let text = match form {
        ReadoutForm::Full => format_selection_readout(start, end, zoom_percent),
        ReadoutForm::Compact => format_selection_readout_compact(start, end, zoom_percent),
    };
    Some(ToolbarReadout {
        text,
        form,
        max_width: READOUT_MAX_WIDTH,
    })
}

/// The docked 44 pt toolbar: Trim, Fade, Normalize, Delete and Silence as secondary buttons, a
/// hairline, the selection readout, a flexible spacer, then `Clean up audio` and the primary
/// `Export audio →`. Every other action lives in the `···` menu, so the bar matches the reference
/// while every control stays reachable (EDT-12/13/14/15/26, EDT-25, EXP-01). Both right-hand
/// actions are 32 pt tall, like the verbs, so the bar reads as one row.
fn toolbar<S: Host>(state: &State, t: &Theme, width: f32) -> El {
    let mut bar = row()
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .px(space::LG)
        .gap(space::SM)
        .items_center()
        .fill(t.canvas)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.hairline);

    let compact = compact_chrome(width);
    for item in toolbar_items(state) {
        bar = match item {
            ToolbarItem::Trim => bar.child(toolbar_action::<S>(
                t,
                state,
                compact,
                EditAction::Trim,
                Glyph::Trim,
                "toolbar-trim",
            )),
            ToolbarItem::Fade => bar.child(fade_button::<S>(state, t, compact)),
            ToolbarItem::Normalize => bar.child(normalize_button::<S>(state, t, compact)),
            ToolbarItem::Delete => bar.child(toolbar_action::<S>(
                t,
                state,
                compact,
                EditAction::Delete,
                Glyph::Delete,
                "toolbar-delete",
            )),
            ToolbarItem::Silence => bar.child(silence_button::<S>(state, t, compact)),
            ToolbarItem::Marker => bar.child(marker_button::<S>(state, t, compact)),
            ToolbarItem::Divider => {
                bar.child(el().key("toolbar-divider").w(1.0).h(20.0).fill(t.hairline))
            }
            ToolbarItem::Readout => {
                let readout = toolbar_readout(width, state.selection_bounds(), state.zoom_percent);
                let (mut label, cap) = readout.map_or_else(
                    || (String::new(), READOUT_MAX_WIDTH),
                    |readout| (readout.text, readout.max_width),
                );
                if state.snap_indicator_until.is_some() && !label.is_empty() {
                    label.push_str(" · \u{232d}");
                }
                bar.child(
                    text(label)
                        .key("selection-readout")
                        .nowrap()
                        .max_w(cap)
                        .truncate()
                        .font(t.mono(12.0, 500.0))
                        .color(t.text),
                )
            }
            ToolbarItem::Spacer => bar.child(el().grow(1.0)),
            ToolbarItem::Zoom => bar.child(zoom_controls::<S>(state, t)),
            ToolbarItem::Cleanup => bar.child(cleanup_action::<S>(state, t, compact)),
            ToolbarItem::Primary => bar.child(primary_action::<S>(state, t)),
        };
    }
    bar
}

/// One toolbar verb. A disabled Trim says why (EDT-12).
fn toolbar_action<S: Host>(
    t: &Theme,
    state: &State,
    compact: bool,
    action: EditAction,
    glyph: Glyph,
    key: &'static str,
) -> El {
    let enabled = state.action_enabled(action);
    let mut button = toolbar_button(t, compact, glyph, action.label(), !enabled)
        .key(key)
        .help_keys([action.shortcut()]);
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

/// The `Normalize` button: opens a popover with the peak level slider and `Apply` (EDT-14).
fn normalize_button<S: Host>(state: &State, t: &Theme, compact: bool) -> El {
    let action = EditAction::Normalize;
    let enabled = state.action_enabled(action);
    let mut button = toolbar_button(t, compact, Glyph::Normalize, action.label(), !enabled)
        .key("toolbar-normalize")
        .help("Set a peak level and normalize")
        .help_keys([action.shortcut()]);
    if enabled {
        button = button.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_normalize_menu();
            }
        });
    }
    button
}

/// The Normalize popover, under its button: the target peak level on a slider, where it applies,
/// and `Apply`. Nothing changes until `Apply` (EDT-14).
fn normalize_popover<S: Host>(state: &State, t: &Theme) -> El {
    const TRACK: f32 = 248.0;
    let db = state.normalize_db;
    let scope = if state
        .selection
        .is_some_and(|selection| !selection.is_empty())
    {
        "Applies to the selection"
    } else {
        "Applies to the whole take"
    };
    let display = format!("{db:.1} dBFS");
    let slider = slider_track::<S>(
        t,
        db,
        SliderSpec {
            min: NORMALIZE_MIN_DB,
            max: NORMALIZE_MAX_DB,
            step: NORMALIZE_STEP_DB,
            display: &display,
            label: "Normalize peak level",
            disabled: false,
        },
        TRACK,
        |s: &mut S, value| {
            if let Some(state) = s.edit_state_mut() {
                state.set_normalize_db(value);
            }
        },
    )
    .key("normalize-slider");
    let body = col()
        .w_full()
        .padding(space::SM)
        .gap(space::SM)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text("Peak level")
                        .nowrap()
                        .font(t.ui(14.0, 600.0))
                        .color(t.text),
                )
                .child(
                    text(display.clone())
                        .key("normalize-readout")
                        .nowrap()
                        .font(t.mono(14.0, 500.0))
                        .color(t.text),
                ),
        )
        .child(slider)
        .child(
            row()
                .w_full()
                .justify_between()
                .child(
                    text(format!("{NORMALIZE_MIN_DB:.0}"))
                        .nowrap()
                        .font(t.mono(11.0, 500.0))
                        .color(t.text_muted),
                )
                .child(
                    text(format!("{NORMALIZE_MAX_DB:.0} dBFS"))
                        .nowrap()
                        .font(t.mono(11.0, 500.0))
                        .color(t.text_muted),
                ),
        )
        .child(
            text(scope)
                .nowrap()
                .font(t.ui(12.0, 400.0))
                .color(t.text_muted),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    button_quiet(t, "Cancel", false)
                        .key("normalize-cancel")
                        .on_press(|s: &mut S| {
                            if let Some(state) = s.edit_state_mut() {
                                state.normalize_menu = false;
                            }
                        }),
                )
                .child(
                    button_primary(t, "Apply", false)
                        .key("normalize-apply")
                        .on_press_tx(|s: &mut S, tx| {
                            if let Some(state) = s.edit_state_mut() {
                                state.normalize_menu = false;
                                run_action(state, EditAction::Normalize, tx);
                            }
                        }),
                ),
        );
    popover(t, body)
        .w(280.0)
        .anchored("toolbar-normalize", Side::Bottom, Align::Start, 6.0)
}

/// A transparent cover that closes the Normalize popover on a click anywhere else.
fn normalize_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.normalize_menu = false;
            }
        })
}

/// The `Fade` button: a half-filled level box, opening the two fade actions.
fn fade_button<S: Host>(state: &State, t: &Theme, compact: bool) -> El {
    let enabled = state.has_take();
    let mut button = toolbar_button(t, compact, Glyph::FadeLevel, "Fade", !enabled)
        .key("fade-trigger")
        .help("Fade in or fade out")
        .help_keys(["F"]);
    if enabled {
        button = button.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.fade_menu = !state.fade_menu;
                state.close_silence_menu();
                state.close_marker_editor();
                state.menu_open = false;
            }
        });
    }
    button
}

/// The `Silence` toolbar button: opens a popover offering `Silence selection` (`Backspace`) and
/// `Truncate silence…` (automatic dead-air shortening with live preview).
fn silence_button<S: Host>(state: &State, t: &Theme, compact: bool) -> El {
    let enabled = state.has_take();
    let mut button = toolbar_button(t, compact, Glyph::Silence, "Silence", !enabled)
        .key("toolbar-silence")
        .help("Silence selection or truncate long pauses")
        .help_keys(["Backspace"]);
    if enabled {
        button = button.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_silence_menu();
            }
        });
    }
    button
}

/// The `Marker` toolbar button (`B`): drops a bookmark at the current playhead.
fn marker_button<S: Host>(state: &State, t: &Theme, compact: bool) -> El {
    let enabled = state.has_take();
    let mut button = toolbar_button(t, compact, Glyph::Marker, "Marker", !enabled)
        .key("toolbar-marker")
        .help("Drop marker at playhead")
        .help_keys(["B"]);
    if enabled {
        button = button.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.drop_marker();
            }
        });
    }
    button
}

/// The Silence button's popover: `Silence selection` + `Truncate silence…` controls & preview.
fn silence_popover<S: Host>(state: &State, t: &Theme) -> El {
    let mut list = col().w_full().gap(space::XS);
    list = list.child(menu_row::<S>(
        t,
        Glyph::Silence,
        "Silence selection",
        "silence-selection",
        state.action_enabled(EditAction::Silence),
        |s, tx| {
            if let Some(state) = s.edit_state_mut() {
                state.close_silence_menu();
                run_action(state, EditAction::Silence, tx);
            }
        },
    ));
    // Slice 9: borrow the take's own quiet room tone for the selection, so the
    // gap sounds like the recording instead of a dead cut.
    list = list.child(menu_row::<S>(
        t,
        Glyph::Mic,
        "Fill with room tone",
        "fill-room-tone",
        state
            .selection
            .is_some_and(|selection| !selection.is_empty()),
        |s, tx| {
            if let Some(state) = s.edit_state_mut() {
                state.close_silence_menu();
                if let Some(message) = state.apply_room_tone() {
                    state.show_toast(message, tx.clock() + TOAST_SECS);
                    tx.wake_after(Duration::from_secs(6));
                    tx.wake_after(RENDER_POLL_INTERVAL);
                }
            }
        },
    ));

    if !state.truncate_expanded {
        list = list.child(menu_row::<S>(
            t,
            Glyph::Trim,
            "Truncate silence…",
            "truncate-silence-expand",
            state.has_take(),
            |s, _| {
                if let Some(state) = s.edit_state_mut() {
                    state.expand_truncate_silence();
                }
            },
        ));
        return popover(t, list).w(212.0).anchored(
            "toolbar-silence",
            Side::Bottom,
            Align::Start,
            6.0,
        );
    }

    let settings = state.silence_settings;
    let threshold_text = format!("\u{2212}{:.0} dB", settings.threshold_db.abs());
    let min_pause_text = format!("{:.2} s", settings.min_silence_secs);
    let keep_text = format!("{:.2} s", settings.keep_secs);

    let count = state.silence_preview_ranges.len();
    let saved_frames: usize = state.silence_preview_ranges.iter().map(|r| r.len()).sum();
    let saved_secs = saved_frames as f64 / f64::from(state.sample_rate.max(1));
    let summary = if count == 0 {
        "No pauses longer than minimum".to_owned()
    } else {
        let noun = if count == 1 { "pause" } else { "pauses" };
        format!("Found {count} {noun} · saves {saved_secs:.1} s")
    };

    let controls = col()
        .w_full()
        .px(space::SM)
        .py(space::XS)
        .gap(space::SM)
        .child(
            text("Truncate silence")
                .nowrap()
                .font(t.ui(13.0, 600.0))
                .color(t.text),
        )
        .child(control_label(t, "Threshold"))
        .child(slider(
            t,
            settings.threshold_db,
            SliderSpec {
                min: SILENCE_THRESHOLD_MIN_DB,
                max: SILENCE_THRESHOLD_MAX_DB,
                step: 1.0,
                display: &threshold_text,
                label: "Silence threshold",
                disabled: false,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    let mut next = state.silence_settings;
                    next.threshold_db = value.round();
                    state.update_silence_settings(next);
                }
            },
        ))
        .child(control_label(t, "Pauses longer than"))
        .child(slider(
            t,
            settings.min_silence_secs,
            SliderSpec {
                min: MIN_SILENCE_MIN_SECS,
                max: MIN_SILENCE_MAX_SECS,
                step: 0.05,
                display: &min_pause_text,
                label: "Minimum pause length",
                disabled: false,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    let mut next = state.silence_settings;
                    next.min_silence_secs = (value * 20.0).round() / 20.0;
                    state.update_silence_settings(next);
                }
            },
        ))
        .child(control_label(t, "Shorten pauses to"))
        .child(slider(
            t,
            settings.keep_secs,
            SliderSpec {
                min: KEEP_SILENCE_MIN_SECS,
                max: KEEP_SILENCE_MAX_SECS,
                step: 0.05,
                display: &keep_text,
                label: "Keep pause length",
                disabled: false,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    let mut next = state.silence_settings;
                    next.keep_secs = (value * 20.0).round() / 20.0;
                    state.update_silence_settings(next);
                }
            },
        ))
        .child(
            text(summary)
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(if count > 0 { t.text } else { t.text_muted }),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(space::SM)
                .child(button_secondary(t, "Cancel", false).on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.close_silence_menu();
                    }
                }))
                .child({
                    let mut apply = button_primary(t, "Shorten pauses", count == 0)
                        .key("truncate-silence-apply");
                    if count > 0 {
                        apply = apply.on_press_tx(|s: &mut S, tx| {
                            if let Some(state) = s.edit_state_mut()
                                && let Some(message) = state.apply_truncate_silence()
                            {
                                state.show_toast(message, tx.clock() + TOAST_SECS);
                                tx.wake_after(Duration::from_secs(6));
                                tx.wake_after(RENDER_POLL_INTERVAL);
                            }
                        });
                    }
                    apply
                }),
        );

    list = list.child(menu_divider(t)).child(controls);
    popover(t, list)
        .w(300.0)
        .anchored("toolbar-silence", Side::Bottom, Align::Start, 6.0)
}

/// Transparent cover that closes the Silence popover on a click anywhere else.
fn silence_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.close_silence_menu();
            }
        })
}

/// Inline rename/delete popover anchored beneath a clicked marker pin on the ruler.
fn marker_popover<S: Host>(state: &State, t: &Theme, index: usize) -> El {
    let time_label = state
        .markers()
        .get(index)
        .map(|marker| format_timecode(marker.frame as f64 / f64::from(state.sample_rate.max(1))))
        .unwrap_or_default();

    let field = input_field::<S>(
        t,
        &state.marker_label_edit,
        "Marker label",
        "Marker name",
        None,
        false,
        |s: &mut S| {
            let state = s
                .edit_state_mut()
                .expect("the marker popover owns its label field");
            &mut state.marker_label_edit
        },
    )
    .key("marker-label-input")
    .w_full()
    .on_input_key(|s: &mut S, event: &KeyEvent, _| {
        if matches!(event.key, Key::Enter) {
            if let Some(state) = s.edit_state_mut() {
                state.commit_marker_rename();
            }
            true
        } else if matches!(event.key, Key::Escape) {
            if let Some(state) = s.edit_state_mut() {
                state.close_marker_editor();
            }
            true
        } else {
            false
        }
    });

    let body = col()
        .w_full()
        .padding(space::XS)
        .gap(space::SM)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text("Marker")
                        .nowrap()
                        .font(t.ui(13.0, 600.0))
                        .color(t.text),
                )
                .child(
                    text(time_label)
                        .nowrap()
                        .font(t.mono(12.0, 500.0))
                        .color(t.text_muted),
                ),
        )
        .child(field)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(space::SM)
                .child(
                    button_quiet(t, "Delete", false)
                        .key("marker-delete")
                        .on_press(|s: &mut S| {
                            if let Some(state) = s.edit_state_mut() {
                                state.delete_editing_marker();
                            }
                        }),
                )
                .child(
                    button_primary(t, "Save", false)
                        .key("marker-save")
                        .on_press(|s: &mut S| {
                            if let Some(state) = s.edit_state_mut() {
                                state.commit_marker_rename();
                            }
                        }),
                ),
        );

    // Must match the pin's key in `ruler_with_markers`, which is the marker's frame.
    let pin_frame = state.markers().get(index).map_or(0, |marker| marker.frame);
    popover(t, body).w(240.0).anchored(
        format!("marker-pin-{pin_frame}"),
        Side::Bottom,
        Align::Center,
        4.0,
    )
}

/// Transparent cover that closes the marker popover on a click anywhere else.
fn marker_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.close_marker_editor();
            }
        })
}

/// The two actions the Fade button offers, with their glyphs and row keys (EDT-13).
pub const FADE_MENU: [(Glyph, &str, &str, EditAction); 2] = [
    (Glyph::FadeIn, "Fade in", "fade-in", EditAction::FadeIn),
    (Glyph::FadeOut, "Fade out", "fade-out", EditAction::FadeOut),
];

/// The Fade button's small menu (EDT-13): `Fade in` and `Fade out`, each with its own glyph.
fn fade_popover<S: Host>(state: &State, t: &Theme) -> El {
    let mut list = col().w(168.0).gap(2.0);
    for (glyph, label, key, action) in FADE_MENU {
        list = list.child(menu_row::<S>(
            t,
            glyph,
            label,
            key,
            state.action_enabled(action),
            move |s, tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.fade_menu = false;
                    run_action(state, action, tx);
                }
            },
        ));
    }
    popover(t, list)
        .w(184.0)
        .anchored("fade-trigger", Side::Bottom, Align::Start, 6.0)
}

/// A transparent cover that closes the Fade menu on a click anywhere else.
fn fade_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.fade_menu = false;
            }
        })
}

/// The overflow menu's items, in order: open another recording in a new window, history, Export
/// and the way back to Record. Zoom lives in the transport bar, so it is not repeated here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverflowItem {
    Open,
    Undo,
    Redo,
    Export,
    Record,
}

pub fn overflow_items() -> [OverflowItem; 5] {
    [
        OverflowItem::Open,
        OverflowItem::Undo,
        OverflowItem::Redo,
        OverflowItem::Export,
        OverflowItem::Record,
    ]
}

/// The Edit overflow menu (EXP-01): every control the 44 pt bar no longer shows, then the
/// appearance switch and the output-device picker (Slice 10).
fn overflow_menu<S: Host>(state: &State, t: &Theme, theme_choice: Option<bool>) -> El {
    let mut list = col().w(236.0).gap(2.0);
    for item in overflow_items() {
        if matches!(
            item,
            OverflowItem::Undo | OverflowItem::Export | OverflowItem::Record
        ) {
            list = list.child(menu_divider(t));
        }
        list = list.child(overflow_entry::<S>(state, t, item));
    }
    list = list
        .child(menu_divider(t))
        .child(menu_label(t, "Appearance"))
        .child(row().w_full().px(space::XS).child(segmented::<S>(
            t,
            &["System", "Light", "Dark"],
            appearance_index(theme_choice),
            "Appearance",
            false,
            |s, index| {
                s.set_theme(match index {
                    1 => Some(false),
                    2 => Some(true),
                    _ => None,
                });
            },
        )))
        .child(menu_divider(t))
        .child(menu_label(t, "Output device"))
        .child(output_device_row::<S>(
            t,
            "System default",
            "output-device-default",
            state.selected_output_device_id.is_none(),
            None,
        ));
    for (index, device) in state.output_devices.iter().enumerate() {
        let key = format!("output-device-{index}");
        let active = state.selected_output_device_id.as_deref() == Some(device.id.as_str());
        list = list.child(output_device_row::<S>(
            t,
            &device.name,
            &key,
            active,
            Some(device.id.clone()),
        ));
    }
    popover(t, list)
        .w(252.0)
        .anchored("edit-overflow", Side::Bottom, Align::End, 6.0)
}

/// A section title inside the overflow menu, in the menu's mono caption style.
fn menu_label(t: &Theme, label: &str) -> El {
    row().h(24.0).w_full().px(space::SM).items_center().child(
        text(label)
            .nowrap()
            .font(t.mono(11.0, 600.0))
            .color(t.text_muted),
    )
}

/// One output-device row: a ready check marks the active device and pressing the row switches
/// playback to it (Slice 10). `device_id` is `None` for the OS default.
fn output_device_row<S: Host>(
    t: &Theme,
    label: &str,
    key: &str,
    active: bool,
    device_id: Option<String>,
) -> El {
    let name = row().grow(1.0).min_w(0.0).child(
        text(label.to_owned())
            .nowrap()
            .truncate()
            .font(t.ui(14.0, 500.0))
            .color(if active { t.text } else { t.text_muted }),
    );
    row()
        .key(key)
        .h(32.0)
        .w_full()
        .px(space::SM)
        .gap(space::SM)
        .center_y()
        .radius(radius::SM)
        .fill(t.surface.alpha(0.0))
        .role("button")
        .label(label)
        .child(icon(Glyph::Check, if active { t.ready } else { t.clear() }))
        .child(name)
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(move |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.select_output_device(device_id.clone());
            }
        })
}

/// One overflow row, with its glyph and the state that decides whether it can run.
fn overflow_entry<S: Host>(state: &State, t: &Theme, item: OverflowItem) -> El {
    let has_take = state.has_take();
    match item {
        OverflowItem::Open => menu_row::<S>(
            t,
            Glyph::Folder,
            "Open recording…",
            "overflow-open",
            true,
            |s, tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.menu_open = false;
                }
                // The pick opens in another window; this take stays open and unchanged.
                tx.open_file(
                    crate::window::open_dialog_options(),
                    |s: &mut S, result, _| match result {
                        Ok(Some(path)) => s.open_in_new_window(path),
                        Ok(None) => {}
                        Err(error) => {
                            if let Some(state) = s.edit_state_mut() {
                                state.set_notice(error.to_string());
                            }
                        }
                    },
                );
            },
        ),
        OverflowItem::Undo => menu_row::<S>(
            t,
            Glyph::Undo,
            "Undo",
            "overflow-undo",
            state.can_undo(),
            |s, _tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.menu_open = false;
                    state.undo_step();
                }
            },
        ),
        OverflowItem::Redo => menu_row::<S>(
            t,
            Glyph::Redo,
            "Redo",
            "overflow-redo",
            state.can_redo(),
            |s, _tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.menu_open = false;
                    state.redo_step();
                }
            },
        ),
        OverflowItem::Export => menu_row::<S>(
            t,
            Glyph::Export,
            "Export…",
            "overflow-export",
            has_take,
            |s, tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.menu_open = false;
                    state.open_export();
                    tx.wake_after(Duration::from_millis(16));
                }
            },
        ),
        OverflowItem::Record => menu_row::<S>(
            t,
            Glyph::Mic,
            "New recording",
            "overflow-record",
            true,
            |s, _tx| s.leave_edit(),
        ),
    }
}

/// A hairline between menu groups.
fn menu_divider(t: &Theme) -> El {
    el().w_full().h(1.0).my(space::XS).fill(t.hairline)
}

/// A transparent cover that closes the overflow menu on a click anywhere else.
fn menu_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.menu_open = false;
            }
        })
}

/// A transparent cover that closes the dock's preset menu on a click anywhere else.
fn cleanup_preset_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.cleanup_preset_menu = false;
            }
        })
}

/// One Found chip (CLN-19): the finding's name, a toggle for its pass. On is the inverse fill, so
/// it reads without colour; the hit area is 32 pt tall.
fn found_chip<S: Host>(t: &Theme, kind: FindingKind, severity: Severity, on: bool) -> El {
    let label = found_label(kind);
    let (fill, ink) = if on {
        (t.text, t.canvas)
    } else {
        (t.surface_subtle, t.text)
    };
    row()
        .key(format!("cleanup-found-{label}"))
        .h(32.0)
        .px(space::SM + 4.0)
        .center_y()
        .radius(radius::FULL)
        .fill(fill)
        .role("button")
        .label(format!(
            "{label}, {severity:?}: {}",
            if on { "on" } else { "off" }
        ))
        .help(format!(
            "{severity:?} {label}: click to turn its pass on or off"
        ))
        .child(text(label).nowrap().font(t.ui(13.0, 500.0)).color(ink))
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(move |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_cleanup_found(kind);
            }
        })
}

/// The Start from menu (the narrow form of the control): `Suggested` when the scan found
/// something, the presets, then `Nothing`; the current one ticked, opening upward from the dock.
fn cleanup_preset_popover<S: Host>(state: &State, t: &Theme) -> El {
    let active = state.cleanup_start_selected();
    let mut list = col().w(200.0).gap(2.0);
    for (index, from) in start_options(state.cleanup_has_suggestion())
        .into_iter()
        .enumerate()
    {
        let on = active == Some(from);
        let preset_label = from.label();
        list = list.child(
            row()
                .key(format!("cleanup-preset-{index}"))
                .h(32.0)
                .w_full()
                .px(space::SM)
                .gap(space::SM)
                .center_y()
                .radius(radius::SM)
                .fill(t.surface.alpha(0.0))
                .role("button")
                .label(preset_label)
                .child(
                    text(preset_label)
                        .nowrap()
                        .grow(1.0)
                        .font(t.ui(14.0, 500.0))
                        .color(t.text),
                )
                .child(if on {
                    icon(Glyph::Check, t.text)
                } else {
                    el().size(16.0, 16.0)
                })
                .hover_fill(t.surface_subtle)
                .hover_motion(MOTION, MOTION)
                .focusable(true)
                .focus_ring(2.0, 2.0, t.text)
                .on_press(move |s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cleanup_preset_menu = false;
                        state.start_cleanup_from(from);
                    }
                }),
        );
    }
    popover(t, list)
        .w(216.0)
        .anchored("cleanup-preset-trigger", Side::Top, Align::Start, 6.0)
}

/// The 20% dim over the canvas while the Export sheet is open (EXP-02). Like the Cleanup scrim
/// it leaves the top bar and transport readable; black dims in both themes.
fn export_scrim() -> El {
    el().pin(Some(0.0), Some(56.0), Some(0.0), Some(TRANSPORT_HEIGHT))
        .fill(Color::BLACK.alpha(0.20))
}

/// A full-window layer that centers the 440 pt Export sheet (EXP-02). The sheet is capped to the
/// window (one `LG` margin on every side) so a small window never pushes the options or the
/// footer buttons off screen: the body scrolls instead.
fn export_layer<S: Host>(state: &State, t: &Theme, window: (f32, f32)) -> El {
    let max_width = (window.0 - 2.0 * space::LG).max(0.0);
    let max_height = (window.1 - 2.0 * space::LG).max(0.0);
    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(export_sheet::<S>(state, t, max_width, max_height))
}

/// The 20% dim under the shortcuts sheet. Like the Export sheet it leaves the top bar and
/// transport readable; black dims in both themes.
fn shortcuts_scrim() -> El {
    el().pin(Some(0.0), Some(56.0), Some(0.0), Some(TRANSPORT_HEIGHT))
        .fill(Color::BLACK.alpha(0.20))
}

/// A full-window layer that centers the 440 pt shortcuts sheet (S12a). The sheet itself is
/// host-agnostic ([`shortcuts_sheet`]) so the Record screen can open the same map; this layer adds
/// Edit's close control, and the modal dismissal that makes Esc and a click outside close it.
fn shortcuts_layer<S: Host>(t: &Theme) -> El {
    let close =
        button_icon(t, Glyph::Close, "Close shortcuts", None, false).on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.close_shortcuts();
            }
        });
    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(shortcuts_sheet(t, close).modal(true, |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.close_shortcuts();
            }
        }))
}

/// The `?` sheet: one 440 pt surface listing the 03 § Keyboard map, grouped by Record / Edit /
/// Selection / Transport. Host-agnostic: the caller passes its own close control, wired to its
/// own state, and adds the modal dismissal. Closed by X, Esc (top layer) or a click outside, like
/// every sheet.
pub(crate) fn shortcuts_sheet(t: &Theme, close: El) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(space::SM)
        .child(
            text("Keyboard shortcuts")
                .nowrap()
                .font(t.ui(22.0, 600.0))
                .color(t.text),
        )
        .child(el().grow(1.0))
        .child(close);

    let mut groups = col().w_full().gap(space::SM);
    for group in SHORTCUT_GROUPS {
        let mut rows = col().w_full();
        for &(keys, label) in group.rows {
            rows = rows.child(shortcut_row(t, keys, label));
        }
        groups = groups.child(
            col()
                .w_full()
                .gap(space::XS)
                .child(
                    text(group.title)
                        .nowrap()
                        .font(t.mono(11.0, 600.0))
                        .color(t.text_muted),
                )
                .child(rows),
        );
    }

    col()
        .w(SHORTCUTS_SHEET_WIDTH)
        .padding(space::LG)
        .gap(space::MD)
        .radius(radius::LG)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .box_shadow(Shadow {
            y: 12.0,
            blur: 32.0,
            color: t.shadow,
            ..Shadow::default()
        })
        .role("dialog")
        .label("Keyboard shortcuts")
        .child(header)
        .child(
            col()
                .w_full()
                .max_h(560.0)
                .scroll(ScrollSpec::default())
                .child(groups),
        )
}

/// One line of the shortcuts sheet: what it does on the left, the keys on the right.
fn shortcut_row(t: &Theme, keys: &str, label: &str) -> El {
    row()
        .w_full()
        .h(20.0)
        .items_center()
        .gap(space::MD)
        .child(
            text(label)
                .nowrap()
                .grow(1.0)
                .font(t.ui(12.0, 400.0))
                .color(t.text),
        )
        .child(
            text(keys)
                .nowrap()
                .font(t.mono(11.0, 500.0))
                .color(t.text_muted),
        )
}

/// The Export sheet: 440 pt, centered, the standard header close control, and one body per
/// state (EXP-02, EXP-09/10/11).
fn export_sheet<S: Host>(state: &State, t: &Theme, max_width: f32, max_height: f32) -> El {
    let running = state.export_is_running();
    let mut close = button_icon(t, Glyph::Close, "Close export", None, running);
    if !running {
        close = close.on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.request_export_close();
            }
        });
    }
    let header = row()
        .w_full()
        .items_center()
        .gap(space::SM)
        .child(
            text("Export audio")
                .nowrap()
                .font(t.ui(22.0, 600.0))
                .color(t.text),
        )
        .child(el().grow(1.0))
        .child(close);

    col()
        .w(EXPORT_SHEET_WIDTH.min(max_width))
        .max_h(max_height)
        .padding(space::LG)
        .gap(space::MD)
        .radius(radius::LG)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .box_shadow(Shadow {
            y: 12.0,
            blur: 32.0,
            color: t.shadow,
            ..Shadow::default()
        })
        .role("dialog")
        .label("Export audio")
        // EXP-02: X, Esc and click-outside close; a running worker blocks all three.
        .modal(true, |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.request_export_close();
            }
        })
        .child(header)
        .child(export_body::<S>(state, t, max_height))
        .child(export_footer::<S>(state, t))
}

/// The scrolling body of the Export sheet, with an always-visible scroll bar so the lower
/// options and the footer stay reachable in a short window. The content keeps a few points of
/// padding inside the viewport: the viewport clips its children, and without it the focus ring
/// of the file name field and the quiet buttons is cut off at the edges.
fn export_body<S: Host>(state: &State, t: &Theme, max_height: f32) -> El {
    let style = ScrollBarStyle::native(t.text_muted.alpha(0.55), t.text_muted)
        .inside()
        .always_visible()
        .width(6.0)
        .hover_width(8.0);
    let content = col()
        .w_full()
        .padding(space::XS)
        .pr(space::XS + style.strip())
        .child(export_content::<S>(state, t));
    col()
        .key("export-body")
        .w_full()
        .min_h(0.0)
        .shrink()
        .max_h(max_height)
        .scroll(ScrollSpec::default())
        .child(content)
        .scroll_bar_styled(style)
}

/// What the sheet shows for its current phase.
fn export_content<S: Host>(state: &State, t: &Theme) -> El {
    match &state.export_phase {
        ExportPhase::Idle => export_form::<S>(state, t),
        ExportPhase::Running(run) => {
            let cancelling = run.shared.is_cancelling();
            let status = if cancelling {
                "Cancelling…".to_owned()
            } else {
                format_export_progress(run.shared.progress(), run.eta_secs)
            };
            col()
                .w_full()
                .gap(space::MD)
                .child(text(status).nowrap().font(t.ui(14.0, 500.0)).color(t.text))
                .child(export_progress_bar(t, run.shared.progress()))
                .child(
                    text(run.path.display().to_string())
                        .wrap()
                        .font(t.mono(12.0, 500.0))
                        .color(t.text_muted),
                )
        }
        ExportPhase::Done(done) => export_done_body(state, done, t),
        ExportPhase::Cancelled => col()
            .w_full()
            .gap(space::SM)
            .child(
                text("Export cancelled")
                    .nowrap()
                    .font(t.ui(14.0, 500.0))
                    .color(t.text),
            )
            .child(
                text("No file was written.")
                    .nowrap()
                    .font(t.ui(12.0, 500.0))
                    .color(t.text_muted),
            ),
        ExportPhase::Failed(message) => export_error_body(t, message),
    }
}

/// The idle form: format, the format-dependent second row, the file name and the destination.
fn export_form<S: Host>(state: &State, t: &Theme) -> El {
    let format_index = if state.export_flac { 2 } else { 0 };
    let format = segmented_with_disabled::<S>(
        t,
        &["WAV", "MP3", "FLAC"],
        &[false, true, false],
        format_index,
        "Format",
        false,
        |s: &mut S, index| {
            if let Some(state) = s.edit_state_mut() {
                match index {
                    2 => state.export_flac = true,
                    0 => state.export_flac = false,
                    _ => {}
                }
            }
        },
    );

    let second = if state.export_flac {
        // Keep flacenc's defaults rather than invent a level picker: the writer fixes 16-bit
        // and uses the encoder's stock configuration (EXP-04).
        row()
            .w_full()
            .h(40.0)
            .px(space::SM + 4.0)
            .center_y()
            .radius(radius::MD)
            .fill(t.surface_subtle)
            .child(
                text("16-bit FLAC · encoder defaults")
                    .nowrap()
                    .font(t.ui(14.0, 400.0))
                    .color(t.text_muted),
            )
    } else {
        let depth_index = match state.export_wav_format {
            WavFormat::Pcm16 => 0,
            WavFormat::F32 => 1,
        };
        col()
            .w_full()
            .gap(space::SM)
            .child(control_label(t, "Bit depth"))
            .child(segmented::<S>(
                t,
                &["16-bit", "32-bit float"],
                depth_index,
                "Bit depth",
                false,
                |s: &mut S, index| {
                    if let Some(state) = s.edit_state_mut() {
                        state.export_wav_format = if index == 1 {
                            WavFormat::F32
                        } else {
                            WavFormat::Pcm16
                        };
                    }
                },
            ))
    };

    let extension = export_extension(state.export_format());
    let name = input_field::<S>(
        t,
        &state.export_name,
        "File name",
        "Take name",
        None,
        false,
        |s: &mut S| {
            let state = s
                .edit_state_mut()
                .expect("the Export sheet owns its name field");
            &mut state.export_name
        },
    )
    .grow(1.0)
    .on_input_key(|s: &mut S, event: &KeyEvent, tx: &mut Tx| {
        if matches!(event.key, Key::Enter) {
            if let Some(state) = s.edit_state_mut() {
                state.request_export_start(tx);
            }
            true
        } else {
            false
        }
    });
    let name_row = row()
        .w_full()
        .gap(space::SM)
        .items_center()
        .child(name)
        .child(
            text(format!(".{extension}"))
                .nowrap()
                .font(t.mono(14.0, 500.0))
                .color(t.text_muted),
        );

    let loudness_index = match state.export_loudness {
        None => 0,
        Some(LoudnessTarget::Lufs14) => 1,
        Some(LoudnessTarget::Lufs16) => 2,
        Some(LoudnessTarget::Lufs23) => 3,
    };
    let loudness_row = col()
        .w_full()
        .gap(space::SM)
        .child(
            row()
                .w_full()
                .items_center()
                .child(control_label(t, "Loudness"))
                .child(el().grow(1.0))
                .child(
                    text("Matches Cleanup")
                        .nowrap()
                        .font(t.ui(12.0, 500.0))
                        .color(t.text_muted),
                ),
        )
        .child(segmented::<S>(
            t,
            &["Off", "-14", "-16 LUFS", "-23"],
            loudness_index,
            "Export loudness",
            false,
            |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut() {
                    let target = match index {
                        1 => Some(LoudnessTarget::Lufs14),
                        2 => Some(LoudnessTarget::Lufs16),
                        3 => Some(LoudnessTarget::Lufs23),
                        _ => None,
                    };
                    state.set_export_loudness(target);
                }
            },
        ));

    let raw = state.export_name.text.as_str();
    let sanitized = sanitize_file_stem(raw);
    // Slice 10: scope (a selection is required for `Selection only`) and the export rate.
    let has_selection = state
        .selection
        .is_some_and(|selection| !selection.is_empty());
    let scope_index = usize::from(state.export_selection_only && has_selection);
    let scope_row = col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Scope"))
        .child(segmented_with_disabled::<S>(
            t,
            &["Whole take", "Selection only"],
            &[false, !has_selection],
            scope_index,
            "Export scope",
            false,
            |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut() {
                    state.export_selection_only = index == 1;
                }
            },
        ));
    let rate_index = EXPORT_SAMPLE_RATES
        .iter()
        .position(|rate| *rate == state.export_sample_rate)
        .unwrap_or(1);
    let rate_row = col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Sample rate"))
        .child(segmented::<S>(
            t,
            &["44.1 kHz", "48 kHz", "96 kHz"],
            rate_index,
            "Sample rate",
            false,
            |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut() {
                    state.export_sample_rate = EXPORT_SAMPLE_RATES[index];
                }
            },
        ));
    // The size the current scope, rate and format will write, so a long take is never a surprise.
    let total_frames = state.take_frames();
    let export_frames = match (state.export_selection_only, state.selection) {
        (true, Some(selection)) if !selection.is_empty() => selection
            .end
            .min(total_frames)
            .saturating_sub(selection.start.min(total_frames)),
        _ => total_frames,
    };
    let estimated = estimate_export_bytes(
        export_frames,
        state.channels,
        state.sample_rate,
        state.export_sample_rate,
        state.export_format(),
    );
    let size_row = row()
        .w_full()
        .items_center()
        .gap(space::SM)
        .child(
            text("Estimated size")
                .nowrap()
                .font(t.ui(12.0, 500.0))
                .color(t.text_muted),
        )
        .child(el().grow(1.0))
        .child(
            text(format_bytes(estimated))
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text),
        );
    let mut body = col()
        .w_full()
        .gap(space::MD)
        .child(control_label(t, "Format"))
        .child(format)
        .child(
            text("MP3 encoder not available yet")
                .nowrap()
                .font(t.ui(12.0, 500.0))
                .color(t.text_muted),
        )
        .child(second)
        .child(scope_row)
        .child(rate_row)
        .child(loudness_row)
        .child(control_label(t, "File name"))
        .child(name_row);
    if sanitized.is_empty() && !raw.is_empty() {
        body = body.child(
            text("That name has no usable characters.")
                .wrap()
                .font(t.ui(12.0, 500.0))
                .color(t.error),
        );
    } else if sanitized != raw {
        body = body.child(
            text(format!("Saved as “{sanitized}”."))
                .wrap()
                .font(t.ui(12.0, 500.0))
                .color(t.text_muted),
        );
    }
    let destination = state.export_path().display().to_string();
    let destination_row = row()
        .w_full()
        .h(40.0)
        .px(space::SM)
        .gap(space::SM)
        .items_center()
        .radius(radius::SM)
        .fill(t.canvas)
        .border(1.0, t.hairline)
        .child(icon(Glyph::Folder, t.text_muted))
        .child(
            text(destination.clone())
                .grow(1.0)
                .truncate_middle()
                .help(destination)
                .font(t.mono(12.0, 500.0))
                .color(t.text),
        )
        .child(
            button_quiet(t, "Change…", false)
                .key("export-change-dir")
                .help("Choose where the file is saved")
                .on_press_tx(|s: &mut S, tx: &mut Tx| {
                    let Some(state) = s.edit_state_mut() else {
                        return;
                    };
                    // EXP-06: the native folder picker, starting in the current destination.
                    let options = FileDialogOptions {
                        title: "Choose export folder".to_owned(),
                        directory: Some(state.export_dir.clone()),
                        ..FileDialogOptions::default()
                    };
                    tx.open_folder(options, |s: &mut S, result, _tx| {
                        if let Ok(Some(dir)) = result
                            && let Some(state) = s.edit_state_mut()
                        {
                            state.set_export_dir(dir);
                        }
                    });
                }),
        );

    body = body
        .child(control_label(t, "Destination"))
        .child(destination_row)
        .child(size_row);

    // Slice 10: the take's markers as YouTube / podcast chapters, copied or saved. Both act
    // without closing the sheet, so the export form keeps everything the person set up.
    if !state.markers().is_empty() {
        let count = state.markers().len();
        let noun = if count == 1 { "Marker" } else { "Markers" };
        let chapters = row()
            .w_full()
            .items_center()
            .gap(space::SM)
            .child(icon(Glyph::Marker, t.text_muted))
            .child(
                text(format!("{count} {noun} \u{2192} Chapters"))
                    .nowrap()
                    .font(t.ui(12.0, 500.0))
                    .color(t.text_muted),
            )
            .child(el().grow(1.0))
            .child(
                button_quiet(t, "Copy", false)
                    .key("export-chapters-copy")
                    .help("Copy the chapters to the clipboard")
                    .on_press_tx(|s: &mut S, tx: &mut Tx| {
                        let Some(state) = s.edit_state_mut() else {
                            return;
                        };
                        let count = state.markers().len();
                        let chapters = format_youtube_chapters(
                            state.markers(),
                            state.sample_rate,
                            state.take_frames(),
                        );
                        tx.copy(chapters);
                        state.show_toast(
                            format!("Copied {count} chapters to clipboard"),
                            tx.clock() + TOAST_SECS,
                        );
                        tx.wake_after(Duration::from_secs(6));
                    }),
            )
            .child(
                button_quiet(t, "Save .txt", false)
                    .key("export-chapters-save")
                    .help("Save the chapters as a text file")
                    .on_press_tx(|s: &mut S, tx: &mut Tx| {
                        let Some(state) = s.edit_state_mut() else {
                            return;
                        };
                        let chapters = format_youtube_chapters(
                            state.markers(),
                            state.sample_rate,
                            state.take_frames(),
                        );
                        let options = FileDialogOptions {
                            title: "Save chapters".to_owned(),
                            ..FileDialogOptions::default()
                        }
                        .filter("Text", &["txt"]);
                        tx.save_file(options, move |s: &mut S, result, tx| {
                            let path = match result {
                                Ok(Some(path)) => path,
                                Ok(None) => return,
                                Err(error) => {
                                    if let Some(state) = s.edit_state_mut() {
                                        state.show_toast(
                                            format!("Could not save the chapters: {error}"),
                                            tx.clock() + TOAST_SECS,
                                        );
                                    }
                                    return;
                                }
                            };
                            if let Err(error) = std::fs::write(&path, &chapters) {
                                if let Some(state) = s.edit_state_mut() {
                                    state.show_toast(
                                        format!("Could not save the chapters: {error}"),
                                        tx.clock() + TOAST_SECS,
                                    );
                                }
                                return;
                            }
                            if let Some(state) = s.edit_state_mut() {
                                let name = path.file_name().map_or_else(String::new, |name| {
                                    name.to_string_lossy().into_owned()
                                });
                                state.show_toast(
                                    format!("Saved chapters to {name}"),
                                    tx.clock() + TOAST_SECS,
                                );
                            }
                        });
                    }),
            );
        body = body.child(menu_divider(t)).child(chapters);
    }
    body
}

/// The done state: moss check, `Exported`, the name, size and duration (EXP-10).
fn export_done_body(state: &State, done: &ExportDone, t: &Theme) -> El {
    let mut body = col().w_full().gap(space::MD).child(
        row()
            .w_full()
            .gap(space::MD)
            .items_center()
            .child(icon_at(Glyph::Check, t.ready, 1.25))
            .child(
                col()
                    .gap(2.0)
                    .child(
                        text("Exported")
                            .nowrap()
                            .font(t.ui(22.0, 600.0))
                            .color(t.text),
                    )
                    .child(
                        row()
                            .gap(space::XS)
                            .items_center()
                            .child(icon_at(Glyph::File, t.text_muted, 0.875))
                            .child(
                                text(&done.file_name)
                                    .wrap()
                                    .grow(1.0)
                                    .font(t.ui(14.0, 500.0))
                                    .color(t.text),
                            ),
                    )
                    .child(
                        text(format!(
                            "{} · {} s",
                            format_bytes(done.bytes),
                            format_duration(done.duration_secs, 1)
                        ))
                        .nowrap()
                        .font(t.mono(12.0, 500.0))
                        .color(t.text_muted),
                    ),
            ),
    );
    if let Some(message) = state.export_open_error.as_deref() {
        body = body.child(export_error_body(t, message));
    }
    body
}

/// An error row with the real message and no dismissal of its own (EXP-11); the footer carries
/// `Try again` and `Close`.
fn export_error_body(t: &Theme, message: &str) -> El {
    row()
        .w_full()
        .padding(space::SM + 4.0)
        .gap(space::MD)
        .items_center()
        .fill(t.error_tint)
        .border(1.0, t.error)
        .radius(radius::MD)
        .role("alert")
        .label(message)
        .child(
            text(message)
                .wrap()
                .grow(1.0)
                .font(t.ui(14.0, 400.0))
                .color(t.error),
        )
}

/// The 2 pt progress line under the sheet content (EXP-09).
fn export_progress_bar(t: &Theme, fraction: f32) -> El {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    el().w_full()
        .h(2.0)
        .radius(radius::FULL)
        .fill(t.surface_subtle)
        .child(
            el().h(2.0)
                .w_frac(fraction)
                .radius(radius::FULL)
                .fill(t.signal),
        )
}

/// One footer per phase: the form's actions, `Cancel export`, or the done/cancel/error paths.
fn export_footer<S: Host>(state: &State, t: &Theme) -> El {
    let mut footer = row().w_full().gap(space::SM).justify_end();
    match &state.export_phase {
        ExportPhase::Idle => {
            let cancel =
                button_with_icon(t, Glyph::Close, "Cancel", false).on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.request_export_close();
                    }
                });
            footer =
                footer
                    .child(cancel)
                    .child(export_action_button::<S>(state, t, "Export audio"));
        }
        ExportPhase::Running(run) => {
            let cancelling = run.shared.is_cancelling();
            let mut cancel = button_with_icon(t, Glyph::Close, "Cancel export", cancelling);
            if !cancelling {
                cancel = cancel.on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cancel_export();
                    }
                });
            }
            footer = footer.child(cancel);
        }
        ExportPhase::Done(_) => {
            footer = footer
                .child(
                    button_with_icon(t, Glyph::Folder, "Show in Explorer", false).on_press(
                        |s: &mut S| {
                            if let Some(state) = s.edit_state_mut() {
                                state.open_export_folder();
                            }
                        },
                    ),
                )
                .child(button_primary(t, "Done", false).on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.request_export_close();
                    }
                }));
        }
        ExportPhase::Cancelled => {
            footer = footer
                .child(
                    button_with_icon(t, Glyph::Close, "Close", false).on_press(|s: &mut S| {
                        if let Some(state) = s.edit_state_mut() {
                            state.request_export_close();
                        }
                    }),
                )
                .child(export_action_button::<S>(state, t, "Export audio"));
        }
        ExportPhase::Failed(_) => {
            footer = footer
                .child(
                    button_with_icon(t, Glyph::Close, "Close", false).on_press(|s: &mut S| {
                        if let Some(state) = s.edit_state_mut() {
                            state.request_export_close();
                        }
                    }),
                )
                .child(export_action_button::<S>(state, t, "Try again"));
        }
    }
    footer
}

/// The primary export action, disabled by EXP-03's rules.
fn export_action_button<S: Host>(state: &State, t: &Theme, label: &str) -> El {
    let enabled = state.export_can_start();
    let mut button = button_primary(t, label, !enabled);
    if enabled {
        button = button.on_press_tx(|s: &mut S, tx| {
            if let Some(state) = s.edit_state_mut() {
                state.request_export_start(tx);
            }
        });
    } else {
        button = button.help(if state.render_job.is_some() {
            "The take is still processing — wait for it to finish"
        } else {
            "Enter a file name and load a take"
        });
    }
    button
}

/// The one-line status under the dock's controls (CLN-08, CLN-12): an error first, then what the
/// sample is doing. The `bool` is whether it is an error.
fn cleanup_dock_status(state: &State) -> (String, bool) {
    if let Some(message) = &state.cleanup_error {
        return (message.clone(), true);
    }
    if let Some(message) = &state.cleanup_preview_error {
        return (message.clone(), true);
    }
    if state.cleanup_scan_running() {
        return ("Scanning on this device…".to_owned(), false);
    }
    if state.cleanup_draft.to_settings().is_empty() {
        return match state.cleanup_findings() {
            Some(findings) if findings.is_clean() => (coverage_caption(findings), false),
            _ => ("Turn on a pass to preview it".to_owned(), false),
        };
    }
    if state.preview_failed_for_current() {
        return ("Preview failed".to_owned(), true);
    }
    if !state.cleanup_preview_ready() && state.preview_is_processing() {
        return ("Preparing preview…".to_owned(), false);
    }
    // D5: say how much of the take the scan read, since Apply cleans all of it.
    if let Some(findings) = state.cleanup_findings() {
        return (coverage_caption(findings), false);
    }
    match state.cleanup_window_secs() {
        Some((start, end)) => (
            format!(
                "Sample {} – {} · {} s",
                format_timecode(start),
                format_timecode(end),
                format_duration(end - start, 1)
            ),
            false,
        ),
        None => ("No sample".to_owned(), false),
    }
}

/// The Cleanup dock (CLN-14, CLN-20, D-28, D-32): a non-modal band under the timeline, so the
/// lane above stays live. Its height and column widths come from the window alone
/// ([`DockLayout`]). Tall, it is three columns: the Found rows, Start from with Strength and
/// Fine-tune, and the Monitor card with Listen and Apply. Short, it is a strip: the findings as
/// one row of chips, one row of Strength and the rest, and the same card.
fn cleanup_dock<S: Host>(state: &State, t: &Theme, layout: DockLayout) -> El {
    let monitor = cleanup_monitor_card::<S>(state, t, layout);
    let mut dock = row()
        .key("cleanup-dock")
        .w_full()
        .h(layout.height)
        .px(DOCK_PAD_X)
        .py(DOCK_PAD_Y)
        .gap(layout.gap)
        .fill(t.canvas)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.hairline)
        .role("region")
        .label("Cleanup");
    if layout.rows {
        dock = dock
            .child(cleanup_found_column::<S>(state, t, layout))
            .child(cleanup_middle_column::<S>(state, t, layout))
            .child(monitor);
    } else {
        dock = dock
            .child(cleanup_strip_column::<S>(state, t, layout))
            .child(monitor);
    }
    if state.cleanup_applying {
        // CLN-10: an indeterminate progress line while the apply renders on a worker.
        dock = dock.child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h(2.0)
                .child(export_progress_bar(t, 0.4)),
        );
    }
    dock
}

/// The dock's heading: the scan's state, then its findings (CLN-17).
fn cleanup_dock_title(state: &State) -> String {
    match &state.cleanup_scan {
        CleanupScan::Running(_) => "Scanning on this device\u{2026}".to_owned(),
        CleanupScan::Failed(_) => "Scan unavailable".to_owned(),
        CleanupScan::Done(findings) => found_summary(findings),
        CleanupScan::Idle => "Cleanup".to_owned(),
    }
}

/// The heading row over the Found column or the strip: the title, the sample status, and on the
/// right either `Cancel` while an apply runs or the applied mark and `Remove`.
fn cleanup_dock_header<S: Host>(state: &State, t: &Theme) -> El {
    let passes = state.cleanup_pass_count();
    let mut title = text(cleanup_dock_title(state))
        .nowrap()
        .key("cleanup-scan-state")
        .font(t.ui(16.0, 600.0))
        .color(t.text);
    if let CleanupScan::Failed(message) = &state.cleanup_scan {
        title = title.help(message.clone());
    }
    let (status, is_error) = cleanup_dock_status(state);
    let mut header = row()
        .w_full()
        .h(32.0)
        .items_center()
        .gap(space::SM)
        .child(title);
    if !state.cleanup_scan_running() {
        header = header.child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .role(if is_error { "alert" } else { "status" })
                .label(&status)
                .help("Apply cleans the whole take; the scan reads a spread of spots")
                .child(
                    text(status)
                        .nowrap()
                        .font(t.mono(12.0, 500.0))
                        .color(if is_error { t.error } else { t.text_muted }),
                ),
        );
    } else {
        header = header.child(el().grow(1.0));
    }
    if state.cleanup_applying {
        // CLN-10: Cancel discards the pending change without touching the project.
        header = header.child(
            dock_text_button(t, Glyph::Close, "Cancel", "Cancel the cleanup").on_press(
                |s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cancel_cleanup_apply();
                    }
                },
            ),
        );
    } else if passes > 0 {
        let applied = if passes == 1 {
            "Applied".to_owned()
        } else {
            format!("Applied \u{d7}{passes}")
        };
        header = header
            .child(chip(t, ChipTone::Ready, &applied, true))
            .child(
                dock_text_button(
                    t,
                    Glyph::Delete,
                    if passes > 1 { "Remove last" } else { "Remove" },
                    if passes > 1 {
                        "Removes the most recent cleanup pass; earlier passes stay"
                    } else {
                        "Removes the applied cleanup"
                    },
                )
                .on_press_tx(|s: &mut S, tx| {
                    if let Some(state) = s.edit_state_mut() {
                        state.remove_cleanup(tx.clock());
                        tx.wake_after(Duration::from_secs(6));
                        tx.wake_after(RENDER_POLL_INTERVAL);
                    }
                }),
            );
    }
    header
}

/// A 32 pt text button with a leading glyph, quiet until hovered: the dock's secondary actions
/// (`Cancel`, `Remove`) that sit in a row of their own.
fn dock_text_button(t: &Theme, glyph: Glyph, label: &str, help: &str) -> El {
    row()
        .h(32.0)
        .px(space::SM)
        .gap(space::XS)
        .center_y()
        .radius(radius::MD)
        .role("button")
        .label(label.to_owned())
        .help(help.to_owned())
        .child(icon(glyph, t.text_muted))
        .child(
            text(label.to_owned())
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.text_muted),
        )
        .hover_fill(t.surface_subtle)
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
}

/// The Found column of the tall dock (CLN-19): one switch row per finding. The rows share the
/// column's height; when six of them cannot each keep 32 pt, the list scrolls.
fn cleanup_found_column<S: Host>(state: &State, t: &Theme, layout: DockLayout) -> El {
    let mut list = col().w_full().gap(2.0);
    match &state.cleanup_scan {
        CleanupScan::Done(findings) => {
            let items = findings.items();
            let (height, detail) = layout.found_row(items.len());
            for (kind, severity) in items {
                list = list.child(found_row::<S>(
                    t,
                    findings,
                    &state.cleanup_draft,
                    kind,
                    severity,
                    height,
                    detail,
                ));
            }
        }
        CleanupScan::Failed(_) => {
            list = list.child(
                text("Pick a starting point")
                    .nowrap()
                    .font(t.ui(14.0, 400.0))
                    .color(t.text_muted),
            );
        }
        CleanupScan::Running(_) | CleanupScan::Idle => {}
    }
    col()
        .key("cleanup-found")
        .w(layout.found_w)
        .h_full()
        .gap(6.0)
        .child(cleanup_dock_header::<S>(state, t))
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(list),
        )
}

/// One Found row: the pass's switch, what was found, what its pass will do, the severity bar and
/// the scan's reading. The whole row is the control (CLN-19).
fn found_row<S: Host>(
    t: &Theme,
    findings: &aura_dsp::Findings,
    draft: &CleanupDraft,
    kind: FindingKind,
    severity: Severity,
    height: f32,
    detail: bool,
) -> El {
    let label = found_label(kind);
    let title = found_title(findings, kind);
    let on = draft.pass_on(found_pass(kind));
    let bar = match severity {
        Severity::Strong => t.error,
        Severity::Moderate => t.warning,
        _ => t.text_muted,
    };
    let mut copy = col().grow(1.0).min_w(0.0).justify_center().child(
        text(title.clone())
            .nowrap()
            .font(t.ui(14.0, 500.0))
            .color(t.text)
            .a11y_hidden(),
    );
    if detail {
        copy = copy.child(
            text(found_detail(draft, kind))
                .nowrap()
                .font(t.ui(12.0, 400.0))
                .color(t.text_muted)
                .a11y_hidden(),
        );
    }
    row()
        .key(format!("cleanup-found-{label}"))
        .w_full()
        .h(height)
        .px(space::SM)
        .gap(space::MD - 4.0)
        .items_center()
        .radius(radius::MD)
        .fill(t.surface.alpha(0.0))
        .role("switch")
        .label(format!(
            "{title}, {}: {}",
            severity_word(severity),
            if on { "on" } else { "off" }
        ))
        .checked(on)
        .help(format!("{title}: click to turn its pass on or off"))
        .child(toggle_track(t, on))
        .child(copy)
        .child(
            el().size(54.0, 5.0)
                .radius(radius::FULL)
                .fill(t.surface_subtle)
                .child(
                    el().size(54.0 * severity_fill(severity), 5.0)
                        .radius(radius::FULL)
                        .fill(bar),
                ),
        )
        .child(
            text(found_measure(findings, kind, severity))
                .nowrap()
                .w(78.0)
                .align(Align::End)
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        )
        .hover_fill(t.surface_subtle)
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(move |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_cleanup_found(kind);
            }
        })
}

/// A Start from chip: ink when it is the draft's starting point, a quiet fill otherwise.
fn preset_chip<S: Host>(t: &Theme, index: usize, from: StartFrom, on: bool) -> El {
    let (fill, ink) = if on {
        (t.text, t.canvas)
    } else {
        (t.surface_subtle, t.text)
    };
    row()
        .key(format!("cleanup-preset-chip-{index}"))
        .h(32.0)
        .px(space::SM + 4.0)
        .center_y()
        .radius(radius::FULL)
        .fill(fill)
        .role("radio")
        .label(from.label())
        .checked(on)
        .child(
            text(from.label())
                .nowrap()
                .font(t.ui(13.0, 500.0))
                .color(ink),
        )
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(move |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.start_cleanup_from(from);
            }
        })
}

/// The Start from menu's trigger: the current choice and a chevron (CLN-18).
fn preset_menu_trigger<S: Host>(state: &State, t: &Theme) -> El {
    let selected = state.cleanup_start_selected();
    let label = selected.map_or("Custom", StartFrom::label);
    row()
        .key("cleanup-preset-trigger")
        .w(150.0)
        .h(34.0)
        .px(space::SM + 4.0)
        .gap(space::SM)
        .items_center()
        .radius(radius::MD)
        .fill(t.surface_subtle)
        .role("button")
        .label(format!("Start from: {label}"))
        .child(
            text(label)
                .nowrap()
                .grow(1.0)
                .font(t.ui(14.0, 500.0))
                .color(t.text),
        )
        .child(
            icon(Glyph::ChevronDown, t.text_muted).rotate(if state.cleanup_preset_menu {
                std::f32::consts::PI
            } else {
                0.0
            }),
        )
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.cleanup_preset_menu = !state.cleanup_preset_menu;
            }
        })
}

/// Start from as chips that wrap onto at most two rows.
fn preset_chips<S: Host>(state: &State, t: &Theme) -> El {
    let selected = state.cleanup_start_selected();
    let mut chips = row().key("cleanup-presets").w_full().flex_wrap().gap(6.0);
    for (index, from) in start_options(state.cleanup_has_suggestion())
        .into_iter()
        .enumerate()
    {
        chips = chips.child(preset_chip::<S>(t, index, from, selected == Some(from)));
    }
    chips
}

/// The Strength value as the control reads it: `Off`, `NN%` or `Custom`.
fn strength_display(draft: &CleanupDraft) -> String {
    match strength_readout(draft) {
        StrengthReadout::Off => "Off".to_owned(),
        StrengthReadout::At(strength) => format!("{:.0}%", strength * 100.0),
        StrengthReadout::Custom => "Custom".to_owned(),
    }
}

/// The Strength slider, `width` points wide: one macro over the repair passes (CLN-14).
fn strength_slider<S: Host>(state: &State, t: &Theme, display: &str, width: f32) -> El {
    slider_track(
        t,
        (strength_knob(&state.cleanup_draft) * 100.0).round(),
        SliderSpec {
            min: 0.0,
            max: 100.0,
            step: 1.0,
            display,
            label: "Cleanup strength",
            disabled: false,
        },
        width,
        |s: &mut S, value| {
            if let Some(state) = s.edit_state_mut() {
                state.set_cleanup_strength(value.round() / 100.0);
            }
        },
    )
    .key("cleanup-strength")
}

/// The Fine-tune toggle (CLN-21): it shows or hides the docked sheet, which is unchanged.
fn fine_tune_button<S: Host>(state: &State, t: &Theme) -> El {
    button_toolbar(
        t,
        Glyph::ChevronDown,
        if state.cleanup_fine_open {
            "Hide"
        } else {
            "Fine-tune"
        },
        false,
    )
    .key("cleanup-fine-toggle")
    .help("Per-pass controls: high-pass, noise, hum, de-ess, tone, leveler, loudness")
    .on_press(|s: &mut S| {
        if let Some(state) = s.edit_state_mut() {
            state.cleanup_fine_open = !state.cleanup_fine_open;
        }
    })
}

/// The middle column of the tall dock: Start from, Strength and Fine-tune.
fn cleanup_middle_column<S: Host>(state: &State, t: &Theme, layout: DockLayout) -> El {
    let options = start_options(state.cleanup_has_suggestion());
    let presets = if layout.start_chips_wrap(options.len()) {
        preset_chips::<S>(state, t)
    } else {
        preset_menu_trigger::<S>(state, t)
    };
    let display = strength_display(&state.cleanup_draft);
    col()
        .key("cleanup-middle")
        .w(layout.mid_w)
        .h_full()
        .gap(space::SM)
        .child(control_label(t, "Start from"))
        .child(presets)
        .child(
            row()
                .w_full()
                .items_center()
                .child(
                    text("Strength")
                        .nowrap()
                        .font(t.ui(15.0, 600.0))
                        .color(t.text),
                )
                .child(el().grow(1.0))
                .child(
                    text(display.clone())
                        .nowrap()
                        .font(t.mono(15.0, 500.0))
                        .color(t.text),
                ),
        )
        .child(strength_slider::<S>(state, t, &display, layout.mid_w))
        .child(el().grow(1.0))
        .child(row().child(fine_tune_button::<S>(state, t)))
}

/// The short dock's left side: the heading, the findings as chips, and one row of Strength,
/// Start from, Fine-tune and Close. The slider takes whatever width the rest leaves.
fn cleanup_strip_column<S: Host>(state: &State, t: &Theme, layout: DockLayout) -> El {
    let mut chips = row().w_full().h(32.0).gap(space::SM).items_center();
    match &state.cleanup_scan {
        CleanupScan::Done(findings) => {
            for (kind, severity) in findings.items() {
                chips = chips.child(found_chip::<S>(
                    t,
                    kind,
                    severity,
                    state.cleanup_draft.pass_on(found_pass(kind)),
                ));
            }
        }
        CleanupScan::Failed(_) => {
            chips = chips.child(
                text("Pick a starting point")
                    .nowrap()
                    .font(t.ui(14.0, 400.0))
                    .color(t.text_muted),
            );
        }
        CleanupScan::Running(_) | CleanupScan::Idle => {}
    }

    // Everything on the controls row but the slider has a known width; the slider gets the rest.
    const LABEL_W: f32 = 64.0;
    const VALUE_W: f32 = 56.0;
    const FINE_W: f32 = 120.0;
    const CLOSE_W: f32 = 32.0;
    const MENU_W: f32 = 150.0;
    const COLUMN_GAP: f32 = space::MD - 4.0;
    const MIN_SLIDER: f32 = 140.0;
    let options = start_options(state.cleanup_has_suggestion());
    let chips_w = options.len() as f32 * 80.0 + 8.0;
    let fixed = LABEL_W + VALUE_W + FINE_W + CLOSE_W + 5.0 * COLUMN_GAP;
    let inline = layout.zone_w - fixed - chips_w >= MIN_SLIDER;
    let presets = if inline {
        let labels: Vec<&str> = options.iter().map(|option| option.label()).collect();
        let picks = options.clone();
        let selected = state.cleanup_start_selected();
        segmented_compact::<S>(
            t,
            &labels,
            options
                .iter()
                .position(|option| Some(*option) == selected)
                .unwrap_or(usize::MAX),
            "Start from",
            false,
            move |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut()
                    && let Some(from) = picks.get(index).copied()
                {
                    state.start_cleanup_from(from);
                }
            },
        )
        .w(chips_w)
        .key("cleanup-presets")
    } else {
        preset_menu_trigger::<S>(state, t)
    };
    let start_w = if inline { chips_w } else { MENU_W };
    let slider_w = (layout.zone_w - fixed - start_w).clamp(100.0, 320.0);
    let display = strength_display(&state.cleanup_draft);
    let controls = row()
        .w_full()
        .h(36.0)
        .items_center()
        .gap(COLUMN_GAP)
        .child(control_label(t, "Strength").w(LABEL_W))
        .child(strength_slider::<S>(state, t, &display, slider_w))
        .child(
            text(display)
                .nowrap()
                .w(VALUE_W)
                .align(Align::End)
                .font(t.mono(14.0, 500.0))
                .color(t.text),
        )
        .child(presets)
        .child(el().grow(1.0))
        .child(fine_tune_button::<S>(state, t))
        .child(close_button::<S>(t));

    col()
        .key("cleanup-strip")
        .w(layout.zone_w)
        .h_full()
        .gap(space::SM)
        .child(cleanup_dock_header::<S>(state, t))
        .child(chips)
        .child(el().grow(1.0))
        .child(controls)
}

/// The Close control (CLN-14): it leaves the dock with the draft untouched. `Esc` does the same.
fn close_button<S: Host>(t: &Theme) -> El {
    button_icon(t, Glyph::Close, "Close cleanup", Some("Esc"), false)
        .size(32.0, 32.0)
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.close_cleanup();
            }
        })
}

/// The Monitor card (CLN-15, CLN-16): which segment the loop plays, `Listen`, and Apply. Tall, it
/// also holds Close, with Apply across the bottom; short, Listen is an icon beside Apply and Close
/// sits on the strip's controls row. `1`, `2` and `3` pick the segment; `\` peeks at Original.
fn cleanup_monitor_card<S: Host>(state: &State, t: &Theme, layout: DockLayout) -> El {
    let side = state.cleanup_preview_side;
    let labels = CleanupSide::ALL.map(CleanupSide::label);
    let segments =
        segmented_compact::<S>(t, &labels, side.index(), "Monitor", false, |s, index| {
            if let Some(state) = s.edit_state_mut()
                && let Some(side) = CleanupSide::ALL.get(index).copied()
            {
                state.set_cleanup_preview_side(side);
            }
        })
        .w_full()
        .key("cleanup-monitor");

    // While the loop plays, the button stays live even as a change re-renders the sample, so it
    // never flickers disabled under the user's hand (CLN-13).
    let ready = state.cleanup_preview_ready();
    let playing = state.cleanup_audition_is_playing();
    let usable = ready || playing;
    let glyph = if playing { Glyph::Stop } else { Glyph::Play };
    let name = if playing { "Stop" } else { "Listen" };
    let help = if !usable {
        "Turn on a pass and wait for the sample"
    } else if playing {
        "Stop the looping sample (Space)"
    } else {
        "Loop the sample; every change is heard live (Space)"
    };
    let mut listen = if layout.rows {
        button_with_icon(t, glyph, name, !usable).grow(1.0)
    } else {
        button_icon(t, glyph, name, None, !usable).size(40.0, 40.0)
    }
    .key("cleanup-preview-play")
    .help(help);
    if usable {
        listen = listen.on_press_tx(|s: &mut S, tx: &mut Tx| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_cleanup_preview(tx);
            }
        });
    }

    let apply = if state.cleanup_applying {
        button_primary(t, "Applying\u{2026}", true)
    } else {
        let enabled = state.cleanup_can_apply();
        let passes = state.cleanup_pass_count();
        // CLN-12: a failed worker keeps the dock open with `Try again`.
        let label = if state.cleanup_error.is_some() {
            "Try again"
        } else if passes > 0 {
            "Add cleanup pass"
        } else {
            "Apply cleanup"
        };
        let mut apply = button_primary(t, label, !enabled)
            .key("cleanup-apply")
            .help("Apply to the whole take (Enter)");
        if enabled {
            apply = apply.on_press_tx(|s: &mut S, tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.request_cleanup_apply(tx);
                }
            });
        }
        apply
    };

    let mut card = col()
        .key("cleanup-card")
        .w(layout.card_w)
        .h_full()
        .px(space::SM + 4.0)
        .py(space::SM + 2.0)
        .gap(space::SM)
        .radius(radius::LG)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .child(segments);
    if layout.rows {
        card = card
            .child(
                row()
                    .w_full()
                    .gap(space::SM)
                    .items_center()
                    .child(listen)
                    .child(close_button::<S>(t).size(40.0, 40.0)),
            )
            .child(el().grow(1.0))
            .child(apply.w_full());
    } else {
        card = card.child(
            row()
                .w_full()
                .gap(space::SM)
                .items_center()
                .child(listen)
                .child(apply.grow(1.0)),
        );
    }
    card
}

/// The docked Fine-tune sheet (CLN-21, D-28): the seven pass rows, unchanged, in a 360 pt column
/// beside the lane. It never overlays the lane.
fn cleanup_fine_sheet<S: Host>(state: &State, t: &Theme) -> El {
    let rows = col()
        .w_full()
        .border_sides([1.0, 0.0, 1.0, 0.0], t.hairline)
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::HighPass,
            "High-pass",
            "Cuts desk thumps & AC rumble",
            &high_pass_value(state.cleanup_draft),
            cleanup_high_pass_controls::<S>(t, state),
        ))
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::Noise,
            "Noise removal",
            noise_row_description(state),
            &noise_value(state.cleanup_draft),
            cleanup_noise_controls::<S>(t, state),
        ))
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::Hum,
            "De-hum",
            "Removes mains buzz",
            &hum_value(state.cleanup_draft),
            cleanup_hum_controls::<S>(t, state),
        ))
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::DeEss,
            "De-ess",
            "Softens sharp sibilance",
            &deess_value(state.cleanup_draft),
            cleanup_deess_controls::<S>(t, state),
        ))
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::Tone,
            "Voice tone",
            "Warmth, presence & air",
            &tone_value(state.cleanup_draft),
            cleanup_tone_controls::<S>(t, state),
        ))
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::Leveler,
            "Voice leveler",
            "Evens out quiet & loud phrases",
            &leveler_value(state.cleanup_draft),
            cleanup_leveler_controls::<S>(t, state),
        ))
        .child(cleanup_row::<S>(
            t,
            state,
            CleanupPass::Loudness,
            "Loudness",
            "Matches Export · -1.0 dBTP ceiling",
            &loudness_value(state.cleanup_draft),
            cleanup_loudness_controls::<S>(t, state),
        ));

    let header = row()
        .w_full()
        .h(32.0)
        .items_center()
        .gap(space::SM)
        .child(
            text("Fine-tune")
                .nowrap()
                .font(t.ui(16.0, 600.0))
                .color(t.text),
        )
        .child(el().grow(1.0))
        .child(
            button_icon(t, Glyph::Close, "Hide fine-tune", None, false).on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_fine_open = false;
                }
            }),
        );

    col()
        .key("cleanup-fine")
        .w(CLEANUP_FINE_WIDTH)
        .h_full()
        .padding(space::MD)
        .gap(space::SM)
        .fill(t.surface)
        .border_sides([0.0, 0.0, 0.0, 1.0], t.hairline)
        .role("region")
        .label("Fine-tune")
        .child(header)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(rows),
        )
}

/// The sample region on the lane (CLN-09, D-28): the 7 s that the audition loops, framed on the
/// whole take. Once a pass is on and the render lands, Original sits left of the divider in the
/// waveform ink and Cleaned right of it in the signal accent. Purely visual: the divider handle
/// is [`cleanup_lane_divider`].
fn cleanup_sample_band(
    state: &State,
    t: &Theme,
    view: View,
    width: f32,
    height: f32,
) -> Option<El> {
    let (start, end) = state.cleanup_window_secs()?;
    let x0 = view.time_to_x(start, width);
    let x1 = view.time_to_x(end, width);
    let band = x1 - x0;
    if band < 1.0 || x1 < 0.0 || x0 > width {
        return None;
    }
    let sample_view = View {
        start_secs: 0.0,
        end_secs: (end - start).max(0.0),
    };
    let mut region = el()
        .absolute(x0, 0.0)
        .size(band, height)
        .fill(t.signal.alpha(0.06));
    let active = !state.cleanup_draft.to_settings().is_empty();
    if active && let Some((original, cleaned)) = state.cleanup_preview_peaks() {
        let split = snap_divider(state.cleanup_divider) * band;
        // The sample's own peaks replace the take's inside the region, so both halves line up
        // exactly with what the loop plays.
        region = region
            .fill(t.surface)
            .child(
                el().absolute(0.0, 0.0)
                    .size(split, height)
                    .clip_soft(0.0)
                    .child(
                        canvas(waveform_shape(
                            original.as_ref(),
                            sample_view,
                            band,
                            height,
                            t.waveform,
                            t.hairline,
                        ))
                        .size(band, height),
                    ),
            )
            .child(
                el().absolute(split, 0.0)
                    .size((band - split).max(0.0), height)
                    .clip_soft(0.0)
                    .child(
                        canvas(waveform_shape(
                            cleaned.as_ref(),
                            sample_view,
                            band,
                            height,
                            t.signal,
                            t.hairline,
                        ))
                        .size(band, height)
                        .absolute(-split, 0.0),
                    ),
            );
    }
    region = region
        .child(el().absolute(0.0, 0.0).size(1.0, height).fill(t.signal))
        .child(
            el().absolute((band - 1.0).max(0.0), 0.0)
                .size(1.0, height)
                .fill(t.signal),
        );

    let caption = if active
        && state.cleanup_preview_peaks().is_none()
        && state.preview_failed_for_current()
    {
        Some(("Preview failed", t.error))
    } else if active && state.cleanup_preview_peaks().is_none() && state.preview_is_processing() {
        // CLN-08, D-18: the cleaned side renders on a worker; the lane says so until it lands.
        Some(("Processing…", t.text_muted))
    } else {
        None
    };
    if let Some((caption, color)) = caption {
        region = region.child(
            row()
                .absolute(space::SM, height - 26.0)
                .px(space::XS)
                .radius(radius::SM)
                .fill(t.surface.alpha(0.75))
                .child(
                    text(caption)
                        .nowrap()
                        .font(t.mono(12.0, 500.0))
                        .color(color),
                ),
        );
    }
    // Clipped to the lane so a zoomed-in view never paints outside it.
    Some(
        el().key("cleanup-sample-band")
            .absolute(0.0, 0.0)
            .size(width, height)
            .clip_soft(0.0)
            .inert()
            .child(region),
    )
}

/// Height of the issue band along the top of the lane.
const ISSUE_BAND_H: f32 = 10.0;
/// Hit size of a pin, and the room its label may take (CLN-22; 32 pt minimum target).
const PIN_HIT: f32 = 32.0;
const PIN_LABELLED_W: f32 = 96.0;

/// The issue band (CLN-22): one cell per scanned slice, tinted by its worst severity with the
/// theme's warning and error tints and ruled underneath in their strong colours. Clean slices
/// stay empty. It sits along the top of the lane, below the ruler, and is display only.
fn cleanup_issue_band(t: &Theme, findings: &Findings, view: View, width: f32) -> El {
    let mut band = el()
        .key("cleanup-issue-band")
        .absolute(0.0, 0.0)
        .size(width, ISSUE_BAND_H)
        .clip_soft(0.0)
        .inert();
    for cell in band_cells(findings, view.start_secs, view.end_secs, width) {
        let (tint, ink) = match cell.tint {
            BandTint::Warning => (t.warning_tint, t.warning),
            BandTint::Error => (t.error_tint, t.error),
        };
        band = band.child(
            el().absolute(cell.x0, 0.0)
                .size(cell.x1 - cell.x0, ISSUE_BAND_H)
                .fill(tint)
                .child(
                    el().absolute(0.0, ISSUE_BAND_H - 2.0)
                        .size(cell.x1 - cell.x0, 2.0)
                        .fill(ink.alpha(0.7)),
                ),
        );
    }
    band
}

/// One pin (CLN-22): a dot at the spot, named when there is room, or a `+N` dot for several that
/// are too close to tell apart. A single pin moves the sample window there; a `+N` dot opens the
/// list.
fn cleanup_pin<S: Host>(t: &Theme, index: usize, cluster: &PinCluster, width: f32) -> El {
    let worst = cluster
        .spots
        .iter()
        .map(|spot| spot.severity)
        .max()
        .unwrap_or(Severity::None);
    let ink = if worst == Severity::Strong {
        t.error
    } else {
        t.warning
    };
    let merged = cluster.spots.len() > 1;
    let first = cluster.spots[0];
    let name = if merged {
        format!("{} issues", cluster.spots.len())
    } else {
        format!("{}, {:?}", found_label(first.kind), first.severity)
    };
    let help = if merged {
        format!("{name} close together: click to choose one")
    } else {
        format!(
            "{name} at {}: click to audition here",
            format_timecode(f64::from(first.secs))
        )
    };
    let hit_w = if cluster.labelled {
        PIN_LABELLED_W
    } else {
        PIN_HIT
    };
    let left = (cluster.x - PIN_HIT * 0.5).clamp(0.0, (width - hit_w).max(0.0));
    let mark = if merged {
        row()
            .h(20.0)
            .px(space::SM)
            .center()
            .radius(radius::FULL)
            .fill(t.text)
            .child(
                text(format!("+{}", cluster.spots.len()))
                    .nowrap()
                    .font(t.ui(12.0, 600.0))
                    .color(t.canvas),
            )
    } else {
        row()
            .size(12.0, 12.0)
            .radius(radius::FULL)
            .fill(ink)
            .border(2.0, t.surface)
    };
    let mut pin = row()
        .key(format!("cleanup-pin-{index}"))
        .absolute(left, ISSUE_BAND_H + 4.0)
        .size(hit_w, PIN_HIT)
        .items_center()
        .gap(space::XS)
        .radius(radius::MD)
        .fill(t.clear())
        .role("button")
        .label(&name)
        .help(help)
        .child(row().w(PIN_HIT).h_full().center().child(mark));
    if cluster.labelled {
        pin = pin.child(
            row()
                .px(space::XS)
                .radius(radius::SM)
                .fill(t.surface.alpha(0.85))
                .child(
                    text(found_label(first.kind))
                        .nowrap()
                        .font(t.ui(12.0, 500.0))
                        .color(t.text),
                ),
        );
    }
    let spots = cluster.spots.clone();
    pin.hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press_tx(move |s: &mut S, tx| {
            let Some(state) = s.edit_state_mut() else {
                return;
            };
            if spots.len() > 1 {
                let open = state
                    .cleanup_pin_menu
                    .as_ref()
                    .is_some_and(|(open, _)| *open == index);
                state.cleanup_pin_menu = (!open).then(|| (index, spots.clone()));
            } else {
                state.jump_cleanup_to(spots[0].secs);
                tx.wake_after(RENDER_POLL_INTERVAL);
            }
        })
}

/// A transparent cover that closes the `+N` list on a click anywhere else.
fn cleanup_pin_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.cleanup_pin_menu = None;
            }
        })
}

/// The `+N` list: one row per merged spot, opening below its pin.
fn cleanup_pin_popover<S: Host>(t: &Theme, index: usize, spots: &[aura_dsp::Spot]) -> El {
    let mut list = col().w(200.0).gap(2.0);
    for (row_index, spot) in spots.iter().copied().enumerate() {
        let label = format!(
            "{} · {}",
            found_label(spot.kind),
            format_timecode(f64::from(spot.secs))
        );
        list = list.child(
            row()
                .key(format!("cleanup-pin-item-{row_index}"))
                .h(32.0)
                .w_full()
                .px(space::SM)
                .center_y()
                .radius(radius::SM)
                .fill(t.surface.alpha(0.0))
                .role("button")
                .label(&label)
                .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text))
                .hover_fill(t.surface_subtle)
                .hover_motion(MOTION, MOTION)
                .focusable(true)
                .focus_ring(2.0, 2.0, t.text)
                .on_press_tx(move |s: &mut S, tx| {
                    if let Some(state) = s.edit_state_mut() {
                        state.jump_cleanup_to(spot.secs);
                        tx.wake_after(RENDER_POLL_INTERVAL);
                    }
                }),
        );
    }
    popover(t, list).w(216.0).anchored(
        format!("cleanup-pin-{index}"),
        Side::Bottom,
        Align::Start,
        6.0,
    )
}

/// The pill that says the monitor is on Original because of a Peek (CLN-16), so a flipped
/// monitor is never mistaken for the normal one. Bottom-right of the lane, clear of the pins.
fn cleanup_peek_pill(t: &Theme, width: f32, height: f32) -> El {
    const PILL_W: f32 = 168.0;
    row()
        .key("cleanup-peek-pill")
        .absolute(
            (width - PILL_W - space::SM).max(0.0),
            (height - 24.0 - space::SM).max(0.0),
        )
        .w(PILL_W)
        .h(24.0)
        .center()
        .radius(radius::FULL)
        .fill(t.text)
        .role("status")
        .label("Peeking at Original")
        .inert()
        .child(
            text("Peeking at Original")
                .nowrap()
                .font(t.ui(12.0, 500.0))
                .color(t.canvas),
        )
}

/// The draggable before/after divider on the sample region (CLN-09): a 24 pt hit target that
/// drags, and a double-click that resets it to 50%.
fn cleanup_lane_divider<S: Host>(
    state: &State,
    t: &Theme,
    view: View,
    width: f32,
    height: f32,
) -> Option<El> {
    if state.cleanup_draft.to_settings().is_empty() || state.cleanup_preview_peaks().is_none() {
        return None;
    }
    let (start, end) = state.cleanup_window_secs()?;
    let x0 = view.time_to_x(start, width);
    let band = view.time_to_x(end, width) - x0;
    if band < CLEANUP_DIVIDER_HIT {
        return None;
    }
    let divider_x = x0 + snap_divider(state.cleanup_divider) * band;
    if divider_x < 0.0 || divider_x > width {
        return None;
    }
    let grab_x = (divider_x - CLEANUP_DIVIDER_HIT * 0.5).clamp(0.0, width - CLEANUP_DIVIDER_HIT);
    Some(
        el().key("cleanup-divider")
            .absolute(grab_x, 0.0)
            .size(CLEANUP_DIVIDER_HIT, height)
            .fill(t.clear())
            .cursor(Cursor::ResizeEw)
            .role("slider")
            .label("Before and after divider")
            .help("Drag to compare · double-click to reset")
            .on_drag(move |s: &mut S, drag, _tx| {
                let Some(state) = s.edit_state_mut() else {
                    return;
                };
                match drag.phase {
                    Phase::Down => {
                        drag.data = state.cleanup_divider;
                    }
                    Phase::Move | Phase::Up => {
                        state.set_cleanup_divider(drag.data + drag.dx / band);
                    }
                }
            })
            .on_double_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.set_cleanup_divider(0.5);
                }
            })
            .child(
                el().absolute(CLEANUP_DIVIDER_HIT * 0.5, 0.0)
                    .size(2.0, height)
                    .fill(t.text),
            )
            .child(
                el().size(24.0, 24.0)
                    .absolute(0.0, height * 0.5 - 12.0)
                    .radius(radius::FULL)
                    .fill(t.surface)
                    .border(1.0, t.text)
                    .center()
                    .child(text("⇔").nowrap().font(t.ui(12.0, 500.0)).color(t.text)),
            ),
    )
}

/// One 56 pt pass row: the label body expands it (one at a time), the toggle turns it on or off
/// and an off row dims to 60% with `Off` in the value slot (CLN-03).
fn cleanup_row<S: Host>(
    t: &Theme,
    state: &State,
    pass: CleanupPass,
    label: &str,
    description: &str,
    value: &str,
    controls: El,
) -> El {
    let on = state.cleanup_draft.pass_on(pass);
    let expanded = state.cleanup_expanded == Some(pass);
    let dim = if on { 1.0 } else { 0.6 };

    let chevron = icon(Glyph::ChevronDown, t.text_muted).rotate(if expanded {
        std::f32::consts::PI
    } else {
        0.0
    });
    let body = row()
        .grow(1.0)
        .gap(space::XS)
        .items_center()
        .opacity(dim)
        .role("button")
        .label(format!(
            "{label}, {}",
            if expanded { "expanded" } else { "collapsed" }
        ))
        .child(chevron)
        .child(
            col()
                .gap(2.0)
                .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text))
                .child(
                    text(description)
                        .nowrap()
                        .font(t.ui(12.0, 500.0))
                        .color(t.text_muted),
                ),
        )
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(move |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_cleanup_row(pass);
            }
        });

    let mut right = row().gap(space::SM).items_center().child(
        text(value)
            .nowrap()
            .opacity(dim)
            .font(t.mono(12.0, 500.0))
            .color(if on { t.text } else { t.text_muted }),
    );
    right = right.child(toggle(t, on, None, None, false).label(label).on_press(
        move |s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                let next = !state.cleanup_draft.pass_on(pass);
                state.set_cleanup_pass(pass, next);
            }
        },
    ));

    let header = row()
        .w_full()
        .h(56.0)
        .gap(space::MD)
        .items_center()
        .child(body)
        .child(right);

    if expanded {
        col()
            .w_full()
            .border_sides([0.0, 0.0, 1.0, 0.0], t.hairline)
            .child(header)
            .child(
                col()
                    .w_full()
                    .pb(space::MD)
                    .gap(space::SM)
                    .opacity(dim)
                    .child(controls),
            )
    } else {
        col()
            .w_full()
            .border_sides([0.0, 0.0, 1.0, 0.0], t.hairline)
            .child(header)
    }
}

/// The fixed set of controls for the noise row.
fn cleanup_noise_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let display = noise_value(draft);
    let mut body = col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Amount"))
        .child(
            // The slider, its value and Reset share one row (CLN-04): Reset returns the amount
            // to the default. `Learn noise` stays deferred.
            row()
                .w_full()
                .items_center()
                .gap(space::SM)
                .child(slider(
                    t,
                    draft.noise_db,
                    SliderSpec {
                        min: CLEANUP_NOISE_MIN_DB,
                        max: CLEANUP_NOISE_MAX_DB,
                        step: 1.0,
                        display: &display,
                        label: "Noise reduction amount",
                        disabled: !draft.noise_on,
                    },
                    |s: &mut S, value| {
                        if let Some(state) = s.edit_state_mut() {
                            state.cleanup_draft.noise_db = value;
                        }
                    },
                ))
                .child(el().grow(1.0))
                .child(
                    row()
                        .h(24.0)
                        .px(space::SM)
                        .gap(space::XS)
                        .center()
                        .radius(radius::SM)
                        .role("button")
                        .label("Reset noise removal")
                        .help("Reset noise removal")
                        .child(icon_at(Glyph::Retry, t.text_muted, 0.875))
                        .child(
                            text("Reset")
                                .nowrap()
                                .font(t.ui(12.0, 500.0))
                                .color(t.text_muted),
                        )
                        .hover_fill(t.surface_subtle)
                        .hover_motion(MOTION, MOTION)
                        .focusable(true)
                        .focus_ring(2.0, 2.0, t.text)
                        .on_press(|s: &mut S| {
                            if let Some(state) = s.edit_state_mut() {
                                state.cleanup_draft.noise_db = CLEANUP_NOISE_DEFAULT_DB;
                            }
                        }),
                ),
        )
        .child(cleanup_model_controls::<S>(t, state));
    if let Some((backend, error)) = &state.cleanup_fallback
        && state.cleanup_draft.noise_on
    {
        // D-20: a backend that failed is replaced by the embedded model, and the row says so.
        body = body.child(
            text(format!(
                "{backend} failed, so the take used RNNoise: {error}"
            ))
            .wrap()
            .font(t.ui(12.0, 400.0))
            .color(t.warning),
        );
    }
    body
}

/// The model dropdown in the noise row (D-19, D-20). The closed control shows the chosen model
/// and its state; opened, it lists the embedded model first, then every external backend, each
/// with its own state. An external model that is not installed has its own `Download` button; a
/// running download shows real progress and `Cancel` on its row. Nothing downloads without a
/// press, and a failure is reported under the control with a retry that is another press.
fn cleanup_model_controls<S: Host>(t: &Theme, state: &State) -> El {
    let status_of =
        |selection: BackendSelection| match (selection, aura_ai::backend_ready(selection)) {
            (BackendSelection::Embedded, _) => "Built in",
            (_, true) => "Installed",
            (_, false) => "Not installed",
        };
    let open = state.model_menu_open;
    let chosen = state.cleanup_backend;
    let chevron = icon(Glyph::ChevronDown, t.text_muted).rotate(if open {
        std::f32::consts::PI
    } else {
        0.0
    });
    let trigger = row()
        .key("cleanup-model-trigger")
        .w_full()
        .h(48.0)
        .px(space::SM + 4.0)
        .gap(space::SM)
        .items_center()
        .radius(radius::MD)
        .fill(t.surface_subtle)
        .role("button")
        .label(format!(
            "Model: {}, {}",
            chosen.display_name(),
            status_of(chosen)
        ))
        .child(
            col()
                .grow(1.0)
                .gap(1.0)
                .child(
                    text(chosen.display_name())
                        .nowrap()
                        .font(t.ui(14.0, 500.0))
                        .color(t.text),
                )
                .child(
                    text(status_of(chosen))
                        .nowrap()
                        .font(t.ui(11.0, 400.0))
                        .color(t.text_muted),
                ),
        )
        .child(chevron)
        .hover_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.model_menu_open = !state.model_menu_open;
            }
        });

    let mut body = col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Model"))
        .child(trigger);

    if open {
        let mut list = col()
            .w_full()
            .gap(2.0)
            .padding(space::XS)
            .radius(radius::MD)
            .border(1.0, t.hairline)
            .role("listbox")
            .label("Noise removal model");
        for selection in BackendSelection::all() {
            let active = chosen == selection;
            let status = status_of(selection);
            let downloading = state
                .model_download
                .as_ref()
                .filter(|run| run.selection == selection);
            let can_download = aura_ai::models::for_selection(selection).is_some()
                && !aura_ai::backend_ready(selection)
                && state.model_download.is_none();

            let mut detail = col().grow(1.0).min_w(0.0).gap(1.0).child(
                text(selection.display_name())
                    .nowrap()
                    .font(t.ui(13.0, 500.0))
                    .color(t.text),
            );
            if let Some(run) = downloading {
                let percent = (run.shared.progress() * 100.0).round().clamp(0.0, 100.0) as i32;
                detail = detail.child(
                    text(format!("Downloading… {percent}%"))
                        .nowrap()
                        .font(t.ui(11.0, 400.0))
                        .color(t.text_muted),
                );
            } else {
                detail = detail.child(
                    text(status)
                        .nowrap()
                        .font(t.ui(11.0, 400.0))
                        .color(t.text_muted),
                );
            }

            let mut pick = row()
                .grow(1.0)
                .min_w(0.0)
                .h(44.0)
                .px(space::SM)
                .gap(space::SM)
                .items_center()
                .radius(radius::SM)
                .role("option")
                .label(format!("{}, {status}", selection.display_name()))
                .checked(active)
                .child(icon(Glyph::Check, if active { t.ready } else { t.clear() }))
                .child(detail)
                .hover_fill(t.surface_subtle)
                .hover_motion(MOTION, MOTION)
                .focusable(true)
                .focus_ring(2.0, 2.0, t.text)
                .on_press(move |s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.choose_backend(selection);
                        state.model_menu_open = false;
                    }
                });
            if active {
                pick = pick.fill(t.surface_subtle);
            }

            let mut line = row().w_full().items_center().gap(space::SM).child(pick);
            if downloading.is_some() {
                line = line.child(button_secondary(t, "Cancel", false).on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cancel_model_download();
                    }
                }));
            } else if can_download {
                line = line.child(
                    button_secondary(t, "Download", false)
                        .key(format!("model-download-{}", selection.display_name()))
                        .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                            if let Some(state) = s.edit_state_mut() {
                                state.download_model(selection, tx);
                            }
                        }),
                );
            }
            list = list.child(line);
        }
        body = body.child(list);
    }

    if let Some(fraction) = state.model_download_progress() {
        body = body.child(export_progress_bar(t, fraction));
    } else if !open
        && aura_ai::models::for_selection(chosen).is_some()
        && !aura_ai::backend_ready(chosen)
    {
        body = body.child(
            text("Not installed — the take uses RNNoise until you download it.")
                .wrap()
                .font(t.ui(12.0, 400.0))
                .color(t.text_muted),
        );
    }

    match &state.model_status {
        ModelDownloadStatus::Idle => {}
        ModelDownloadStatus::Installed => {
            body = body.child(
                text("Installed. The next cleanup and preview use it.")
                    .wrap()
                    .font(t.ui(12.0, 400.0))
                    .color(t.ready),
            );
        }
        ModelDownloadStatus::Cancelled => {
            body = body.child(
                text("Download cancelled. Nothing was installed.")
                    .wrap()
                    .font(t.ui(12.0, 400.0))
                    .color(t.text_muted),
            );
        }
        ModelDownloadStatus::Failed(message) => {
            body = body.child(text(message).wrap().font(t.ui(12.0, 400.0)).color(t.error));
        }
    }
    body
}

/// The High-Pass row's controls: the three offered cutoffs (Slice 9).
fn cleanup_high_pass_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let labels: Vec<String> = HIGH_PASS_CHOICES_HZ
        .iter()
        .map(|hz| format!("{hz} Hz"))
        .collect();
    let options: Vec<&str> = labels.iter().map(String::as_str).collect();
    let selected = HIGH_PASS_CHOICES_HZ
        .iter()
        .position(|hz| (f32::from(*hz) - draft.high_pass_hz).abs() < 0.5)
        .unwrap_or(usize::MAX);
    col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Cutoff"))
        .child(
            segmented(
                t,
                &options,
                selected,
                "High-pass cutoff",
                !draft.high_pass_on,
                |s: &mut S, index| {
                    if let Some(state) = s.edit_state_mut()
                        && let Some(hz) = HIGH_PASS_CHOICES_HZ.get(index)
                    {
                        state.cleanup_draft.high_pass_hz = f32::from(*hz);
                    }
                },
            )
            .key("cleanup-high-pass"),
        )
        .child(
            text("Removes rumble below the cutoff and leaves the speech band alone.")
                .wrap()
                .font(t.ui(12.0, 400.0))
                .color(t.text_muted),
        )
}

/// The Voice tone row's controls: Warmth / Presence / Air, each `−6..=+6 dB` in half steps.
fn cleanup_tone_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let warmth = format!("{} dB", signed_db_label(draft.tone_warmth_db));
    let presence = format!("{} dB", signed_db_label(draft.tone_presence_db));
    let air = format!("{} dB", signed_db_label(draft.tone_air_db));
    col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Warmth · low shelf 180 Hz"))
        .child(
            slider(
                t,
                draft.tone_warmth_db,
                SliderSpec {
                    min: TONE_MIN_DB,
                    max: TONE_MAX_DB,
                    step: 0.5,
                    display: &warmth,
                    label: "Warmth",
                    disabled: !draft.tone_on,
                },
                |s: &mut S, value| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cleanup_draft.tone_warmth_db = snap_half_db(value);
                    }
                },
            )
            .key("cleanup-tone-warmth"),
        )
        .child(control_label(t, "Presence · peak 3.2 kHz"))
        .child(
            slider(
                t,
                draft.tone_presence_db,
                SliderSpec {
                    min: TONE_MIN_DB,
                    max: TONE_MAX_DB,
                    step: 0.5,
                    display: &presence,
                    label: "Presence",
                    disabled: !draft.tone_on,
                },
                |s: &mut S, value| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cleanup_draft.tone_presence_db = snap_half_db(value);
                    }
                },
            )
            .key("cleanup-tone-presence"),
        )
        .child(control_label(t, "Air · high shelf 9 kHz"))
        .child(
            slider(
                t,
                draft.tone_air_db,
                SliderSpec {
                    min: TONE_MIN_DB,
                    max: TONE_MAX_DB,
                    step: 0.5,
                    display: &air,
                    label: "Air",
                    disabled: !draft.tone_on,
                },
                |s: &mut S, value| {
                    if let Some(state) = s.edit_state_mut() {
                        state.cleanup_draft.tone_air_db = snap_half_db(value);
                    }
                },
            )
            .key("cleanup-tone-air"),
        )
}

fn cleanup_hum_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let target = match draft.hum_target {
        HumTarget::Hz50 => 0,
        HumTarget::Hz60 => 1,
        HumTarget::Auto => 2,
    };
    // CLN-05 offers 2/3/4 (default 3); a reapply keeps an out-of-range value harmless.
    let harmonics = usize::from(draft.hum_harmonics.clamp(2, 4)) - 2;
    let amount = format!("{:.0}%", draft.hum_amount);
    col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Mains"))
        .child(segmented(
            t,
            &["50", "60", "Auto"],
            target,
            "Mains frequency",
            !draft.hum_on,
            |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_draft.hum_target = match index {
                        0 => HumTarget::Hz50,
                        1 => HumTarget::Hz60,
                        _ => HumTarget::Auto,
                    };
                }
            },
        ))
        .child(control_label(t, "Harmonics"))
        .child(segmented(
            t,
            &["2", "3", "4"],
            harmonics,
            "Harmonics",
            !draft.hum_on,
            |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_draft.hum_harmonics = (index + 2) as u8;
                }
            },
        ))
        .child(control_label(t, "Amount"))
        .child(slider(
            t,
            draft.hum_amount,
            SliderSpec {
                min: 0.0,
                max: 100.0,
                step: 1.0,
                display: &amount,
                label: "De-hum amount",
                disabled: !draft.hum_on,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_draft.hum_amount = value;
                }
            },
        ))
}

fn cleanup_deess_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let center = format!("{:.1} kHz", draft.deess_center_hz / 1000.0);
    let amount = format!("{:.0}", draft.deess_amount);
    col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Center"))
        .child(slider(
            t,
            draft.deess_center_hz,
            SliderSpec {
                min: CLEANUP_DEESS_MIN_HZ,
                max: CLEANUP_DEESS_MAX_HZ,
                step: 100.0,
                display: &center,
                label: "De-ess center",
                disabled: !draft.deess_on,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_draft.deess_center_hz = value;
                }
            },
        ))
        .child(control_label(t, "Amount"))
        .child(slider(
            t,
            draft.deess_amount,
            SliderSpec {
                min: 0.0,
                max: 100.0,
                step: 1.0,
                display: &amount,
                label: "De-ess amount",
                disabled: !draft.deess_on,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_draft.deess_amount = value;
                }
            },
        ))
}

fn cleanup_leveler_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let amount = format!("{:.0}%", draft.leveler_amount);
    col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Amount"))
        .child(slider(
            t,
            draft.leveler_amount,
            SliderSpec {
                min: 0.0,
                max: 100.0,
                step: 1.0,
                display: &amount,
                label: "Voice leveler amount",
                disabled: !draft.leveler_on,
            },
            |s: &mut S, value| {
                if let Some(state) = s.edit_state_mut() {
                    state.cleanup_draft.leveler_amount = value;
                }
            },
        ))
}

fn cleanup_loudness_controls<S: Host>(t: &Theme, state: &State) -> El {
    let draft = state.cleanup_draft;
    let selected = match draft.loudness_target {
        LoudnessTarget::Lufs14 => 0,
        LoudnessTarget::Lufs16 => 1,
        LoudnessTarget::Lufs23 => 2,
    };
    let mut body = col()
        .w_full()
        .gap(space::SM)
        .child(control_label(t, "Target loudness"))
        .child(segmented(
            t,
            &["-14", "-16", "-23"],
            selected,
            "Loudness target",
            !draft.loudness_on,
            |s: &mut S, index| {
                if let Some(state) = s.edit_state_mut() {
                    let target = match index {
                        0 => LoudnessTarget::Lufs14,
                        2 => LoudnessTarget::Lufs23,
                        _ => LoudnessTarget::Lufs16,
                    };
                    state.cleanup_draft.loudness_target = target;
                    if state.cleanup_draft.loudness_on {
                        state.export_loudness = Some(target);
                    }
                }
            },
        ))
        .child(
            row()
                .w_full()
                .child(
                    text("Streaming")
                        .grow(1.0)
                        .nowrap()
                        .font(t.ui(11.0, 500.0))
                        .color(t.text_muted),
                )
                .child(
                    text("Podcasts")
                        .grow(1.0)
                        .align(Align::Center)
                        .nowrap()
                        .font(t.ui(11.0, 500.0))
                        .color(t.text_muted),
                )
                .child(
                    text("Broadcast")
                        .grow(1.0)
                        .align(Align::End)
                        .nowrap()
                        .font(t.ui(11.0, 500.0))
                        .color(t.text_muted),
                ),
        );

    if let Some((Some(before), Some(after))) = state.cleanup_preview_loudness() {
        let delta = after.integrated_lufs - before.integrated_lufs;
        let sign = if delta >= 0.0 { "+" } else { "-" };
        let readout = format!(
            "Sample: {} → {} ({sign}{:.1} dB, peak {:.1} dBTP)",
            format_lufs(before.integrated_lufs),
            format_lufs(after.integrated_lufs),
            delta.abs(),
            after.true_peak_dbtp,
        );
        body = body.child(
            row()
                .w_full()
                .px(space::SM)
                .py(space::XS + 2.0)
                .radius(radius::SM)
                .fill(t.canvas)
                .child(
                    text(readout)
                        .wrap()
                        .font(t.mono(11.0, 500.0))
                        .color(t.text_muted),
                ),
        );
    }
    body
}

fn control_label(t: &Theme, label: &str) -> El {
    text(label)
        .nowrap()
        .font(t.ui(12.0, 500.0))
        .color(t.text_muted)
}

/// `-18 dB` with the typographic minus, or `Off`.
fn noise_value(draft: CleanupDraft) -> String {
    if !draft.noise_on {
        return "Off".to_owned();
    }
    format!("-{:.0} dB", draft.noise_db.abs())
}

/// `80 Hz`, or `Off` (Slice 9).
fn high_pass_value(draft: CleanupDraft) -> String {
    if !draft.high_pass_on {
        return "Off".to_owned();
    }
    format!("{:.0} Hz", draft.high_pass_hz)
}

/// `+2 / +3 / +1 dB`, or `Off` (Slice 9).
fn tone_value(draft: CleanupDraft) -> String {
    if !draft.tone_on {
        return "Off".to_owned();
    }
    format!(
        "{} / {} / {} dB",
        signed_db_label(draft.tone_warmth_db),
        signed_db_label(draft.tone_presence_db),
        signed_db_label(draft.tone_air_db)
    )
}

/// Snap a slider value to the half-dB steps the Voice tone row offers.
fn snap_half_db(value: f32) -> f32 {
    if value.is_finite() {
        (value * 2.0).round() / 2.0
    } else {
        0.0
    }
}

/// `+2`, `\u{2212}1.5` or `+0`: an explicit sign and the design's typographic minus.
fn signed_db_label(value: f32) -> String {
    let rounded = snap_half_db(value);
    let magnitude = rounded.abs();
    let text = if (magnitude - magnitude.round()).abs() < 1e-3 {
        format!("{magnitude:.0}")
    } else {
        format!("{magnitude:.1}")
    };
    if rounded < 0.0 {
        format!("\u{2212}{text}")
    } else {
        format!("+{text}")
    }
}

/// The noise row's second line (D-20): it says when the take fell back to the embedded model,
/// both for a runtime failure and for a picked backend whose files are not installed. The detail
/// lives in the expanded controls; this keeps the collapsed row honest too.
fn noise_row_description(state: &State) -> &'static str {
    let missing = state.cleanup_draft.noise_on
        && state.cleanup_backend != BackendSelection::Embedded
        && !aura_ai::backend_ready(state.cleanup_backend);
    let fell_back = state.cleanup_draft.noise_on && state.cleanup_fallback.is_some();
    if fell_back || missing {
        "Using RNNoise fallback"
    } else {
        "Suppresses room tone"
    }
}

fn hum_value(draft: CleanupDraft) -> String {
    if !draft.hum_on {
        return "Off".to_owned();
    }
    let target = match draft.hum_target {
        HumTarget::Auto => "Auto",
        HumTarget::Hz50 => "50 Hz",
        HumTarget::Hz60 => "60 Hz",
    };
    format!("{target} · {}", draft.hum_harmonics)
}

fn deess_value(draft: CleanupDraft) -> String {
    if !draft.deess_on {
        return "Off".to_owned();
    }
    format!(
        "{:.1} kHz · {:.0}",
        draft.deess_center_hz / 1000.0,
        draft.deess_amount
    )
}

fn leveler_value(draft: CleanupDraft) -> String {
    if !draft.leveler_on {
        return "Off".to_owned();
    }
    format!("{:.0}%", draft.leveler_amount)
}

fn loudness_value(draft: CleanupDraft) -> String {
    if !draft.loudness_on {
        return "Off".to_owned();
    }
    draft.loudness_target.label().to_owned()
}

/// Format an integrated loudness value with the design's typographic minus (`−16.0 LUFS`).
fn format_lufs(lufs: f64) -> String {
    if lufs < 0.0 {
        format!("\u{2212}{:.1} LUFS", lufs.abs())
    } else {
        format!("{lufs:.1} LUFS")
    }
}

/// The quiet autosave state beside the take name (MOD-04): `Saving…`, `Saved`, or a red
/// `Not saved` whose row below carries the real message and `Retry`.
fn autosave_status(autosave: &Autosave, t: &Theme) -> El {
    let (dot, label, color) = match autosave.status() {
        SaveState::Idle => return el(),
        SaveState::Saving => (t.text_muted, "Saving…", t.text_muted),
        SaveState::Saved => (t.ready, "Saved", t.text_muted),
        SaveState::Failed(_) => (t.error, "Not saved", t.error),
    };
    row()
        .gap(space::XS)
        .items_center()
        .role("status")
        .label(label)
        .child(el().size(6.0, 6.0).radius(radius::FULL).fill(dot))
        .child(text(label).nowrap().font(t.ui(12.0, 500.0)).color(color))
}

/// A readable take whose adjacent project could not be loaded: an amber notice, not a modal and
/// not a pending autosave that would overwrite the unreadable project.
fn load_notice_row(t: &Theme, message: &str) -> El {
    row()
        .w_full()
        .padding(space::SM + 4.0)
        .gap(space::MD)
        .items_center()
        .fill(t.warning_tint)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.warning)
        .role("alert")
        .label(message)
        .child(
            text(message)
                .wrap()
                .grow(1.0)
                .font(t.ui(14.0, 400.0))
                .color(t.warning),
        )
}

/// A failed autosave is an inline row with one recovery action, never a modal (GLB-03).
fn autosave_error_row<S: Host>(t: &Theme, message: &str) -> El {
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
            text(format!("Autosave failed: {message}"))
                .wrap()
                .grow(1.0)
                .font(t.ui(14.0, 400.0))
                .color(t.error),
        )
        .child(
            button_with_icon(t, Glyph::Retry, "Retry", false).on_press_tx(|s: &mut S, tx| {
                if let Some(state) = s.edit_state_mut() {
                    state.retry_autosave();
                    tx.wake_after(Duration::from_millis(16));
                }
            }),
        )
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
        .child(
            button_with_icon(t, Glyph::Close, "Dismiss", false).on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.clear_device_error();
                }
            }),
        )
}

/// The ruler strip: a tick and `M:SS(.d)` label per step inside the visible window. Pressing or
/// dragging on it seeks (EDT-01).
fn ruler_strip<S: Host>(t: &Theme, view: View, width: f32) -> El {
    ruler_ticks_el(t, view, width)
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
        })
}

/// Shared visual time ruler (ticks and `M:SS(.d)` labels) used by both Edit and Record.
pub(crate) fn ruler_ticks_el(t: &Theme, view: View, width: f32) -> El {
    let mut rail = el().w_full().h(RULER_HEIGHT);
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

/// The bottom transport bar: play/pause, the mono timecode, optional marker jump controls, and
/// clip gain (EDT-19). The zoom controls (EDT-25) live in the top toolbar. On a narrow
/// window (`compact_chrome`) `Loop` is a glyph and the speed ladder is a dropdown.
fn transport_bar<S: Host>(state: &State, t: &Theme, width: f32) -> El {
    let compact = compact_chrome(width);
    let mut bar = row()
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
        );
    // Slice 7: loop the selection (`L`) and the natural-pitch speed ladder.
    bar = bar
        .child(el().w(1.0).h(20.0).fill(t.hairline))
        .child(loop_button::<S>(state, t, compact))
        .child(if compact {
            speed_dropdown::<S>(state, t)
        } else {
            speed_control::<S>(state, t)
        });
    if !state.markers().is_empty() {
        bar = bar.child(marker_jump_controls::<S>(state, t));
    }
    let bar = bar
        .child(el().grow(1.0))
        .child(output_meter(t, state))
        .child(gain_control::<S>(state, t))
        .child(speaker_button::<S>(state, t));
    // GLB-01: a sheet is the top layer, so the transport stays visible but cannot act. `inert`
    // passes presses through, which makes the play, gain and speaker controls obey the same rule
    // as Space, M and the arrow keys while a sheet is open.
    if state.sheet_open() { bar.inert() } else { bar }
}

/// The `↻ Loop` toggle in the transport bar (`L`): tinted with the selection tint and
/// signal ink while a looped selection is playing back (Slice 7).
fn loop_button<S: Host>(state: &State, t: &Theme, compact: bool) -> El {
    let on = state.loop_enabled;
    let fill = if on { t.selection_tint } else { t.surface };
    let border = if on { t.signal } else { t.hairline };
    let ink = if on { t.signal } else { t.text };
    let face = if compact {
        row().size(32.0, 30.0)
    } else {
        row().h(30.0).px(space::SM + 2.0).gap(space::XS + 2.0)
    };
    face.center()
        .radius(radius::SM)
        .fill(fill)
        .border(1.0, border)
        .role("button")
        .label("Loop selection")
        .key("transport-loop")
        .help("Loop selection")
        .help_keys(["L"])
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_loop();
            }
        })
        .child(
            text(if compact { "↻" } else { "↻ Loop" })
                .nowrap()
                .font(t.ui(if compact { 16.0 } else { 12.0 }, 500.0))
                .color(ink),
        )
        .children((!compact).then(|| {
            text("L")
                .nowrap()
                .font(t.mono(11.0, 500.0))
                .color(ink.alpha(0.75))
        }))
}

/// The compact `1× / 1.25× / 1.5× / 2×` speed switch in the transport bar. It changes
/// playback speed only: the take, its length and the edit list never change (Slice 7).
fn speed_control<S: Host>(state: &State, t: &Theme) -> El {
    let selected = PLAYBACK_RATES
        .iter()
        .position(|rate| (*rate - state.playback_rate).abs() < 0.01)
        .unwrap_or(0);
    row()
        .key("transport-speed")
        .items_center()
        .child(segmented::<S>(
            t,
            &SPEED_LABELS,
            selected,
            "Playback speed",
            !state.has_take(),
            |s, index| {
                if let Some(state) = s.edit_state_mut() {
                    state.set_playback_rate(PLAYBACK_RATES[index]);
                }
            },
        ))
}

/// The playback speed's label, as the ladder and the dropdown both write it.
const SPEED_LABELS: [&str; 4] = ["1×", "1.25×", "1.5×", "2×"];

/// The narrow form of the speed ladder: the current speed and a chevron, opening
/// [`speed_popover`] upward. It changes playback speed only, like [`speed_control`].
fn speed_dropdown<S: Host>(state: &State, t: &Theme) -> El {
    let selected = PLAYBACK_RATES
        .iter()
        .position(|rate| (*rate - state.playback_rate).abs() < 0.01)
        .unwrap_or(0);
    let enabled = state.has_take();
    let mut trigger = row()
        .key("transport-speed")
        .h(30.0)
        .px(space::SM + 2.0)
        .gap(space::XS + 2.0)
        .items_center()
        .radius(radius::SM)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(format!("Playback speed {}", SPEED_LABELS[selected]))
        .help("Playback speed")
        .child(
            text(SPEED_LABELS[selected])
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text),
        )
        .child(
            icon(Glyph::ChevronDown, t.text_muted).rotate(if state.speed_menu {
                std::f32::consts::PI
            } else {
                0.0
            }),
        );
    if enabled {
        trigger = trigger
            .hover_fill(t.surface_subtle)
            .press_fill(t.neutral_90)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.speed_menu = !state.speed_menu;
                }
            });
    } else {
        trigger = trigger.disabled(true).focusable(false).opacity(0.4);
    }
    trigger
}

/// The speed dropdown's menu: the four speeds with the current one ticked.
fn speed_popover<S: Host>(state: &State, t: &Theme) -> El {
    let mut list = col().w(120.0).gap(2.0);
    for (index, label) in SPEED_LABELS.into_iter().enumerate() {
        let on = (PLAYBACK_RATES[index] - state.playback_rate).abs() < 0.01;
        list = list.child(
            row()
                .key(format!("transport-speed-{index}"))
                .h(32.0)
                .w_full()
                .px(space::SM)
                .gap(space::SM)
                .center_y()
                .radius(radius::SM)
                .fill(t.surface.alpha(0.0))
                .role("button")
                .label(format!("Speed {label}"))
                .child(
                    text(label)
                        .nowrap()
                        .grow(1.0)
                        .font(t.mono(12.0, 500.0))
                        .color(t.text),
                )
                .child(if on {
                    icon(Glyph::Check, t.text)
                } else {
                    el().size(16.0, 16.0)
                })
                .hover_fill(t.surface_subtle)
                .press_fill(t.neutral_90)
                .hover_motion(MOTION, MOTION)
                .press_motion(MOTION, MOTION)
                .focusable(true)
                .focus_ring(2.0, 2.0, t.text)
                .on_press(move |s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.speed_menu = false;
                        state.set_playback_rate(PLAYBACK_RATES[index]);
                    }
                }),
        );
    }
    popover(t, list)
        .w(136.0)
        .anchored("transport-speed", Side::Top, Align::Start, 6.0)
}

/// A transparent cover that closes the speed dropdown on a click anywhere else.
fn speed_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.speed_menu = false;
            }
        })
}

/// The zoom controls in the top toolbar (EDT-25): out, the zoom level as a number, in, Fit and
/// Zoom to selection, all as icons. They call the same methods as `-`, `+`, `0` and `Shift+Z`.
fn zoom_controls<S: Host>(state: &State, t: &Theme) -> El {
    let has_take = state.has_take();
    let has_selection = state
        .selection
        .is_some_and(|selection| !selection.is_empty());
    let zoom_button = |glyph: Glyph, label: &str, key: &str, keys: &str, enabled: bool| {
        button_icon(t, glyph, label, Some(keys), !enabled)
            .key(key.to_owned())
            .size(30.0, 30.0)
    };
    row()
        .key("toolbar-zoom")
        .gap(space::XS)
        .items_center()
        .child(
            zoom_button(
                Glyph::ZoomOut,
                "Zoom out",
                "toolbar-zoom-out",
                "-",
                has_take && state.zoom_percent > MIN_ZOOM + 1e-9,
            )
            .on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.zoom_step(false);
                }
            }),
        )
        .child(
            text(format!("{:.0}%", state.zoom_percent))
                .key("toolbar-zoom-level")
                .nowrap()
                .w(48.0)
                .align(Align::Center)
                .font(t.mono(12.0, 500.0))
                .color(t.text)
                .role("status")
                .label(format!("Zoom {:.0}%", state.zoom_percent)),
        )
        .child(
            zoom_button(
                Glyph::ZoomIn,
                "Zoom in",
                "toolbar-zoom-in",
                "+",
                has_take && state.zoom_percent < MAX_ZOOM - 1e-9,
            )
            .on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.zoom_step(true);
                }
            }),
        )
        .child(
            zoom_button(Glyph::Fit, "Fit", "toolbar-zoom-fit", "0", has_take).on_press(
                |s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.zoom_fit();
                    }
                },
            ),
        )
        .child(
            zoom_button(
                Glyph::ZoomSelection,
                "Zoom to selection",
                "toolbar-zoom-selection",
                "Shift+Z",
                has_selection,
            )
            .on_press(|s: &mut S| {
                if let Some(state) = s.edit_state_mut() {
                    state.zoom_to_selection();
                }
            }),
        )
}

/// Compact `‹ ⚑ i / N ›` marker navigator in the transport bar (`[` / `]`).
fn marker_jump_controls<S: Host>(state: &State, t: &Theme) -> El {
    let (active, total) = state.current_marker_position();
    let count_text = match active {
        Some(idx) => format!("{idx} / {total}"),
        None => format!("– / {total}"),
    };
    row()
        .key("marker-nav")
        .h(30.0)
        .px(space::XS)
        .gap(space::XS)
        .items_center()
        .radius(radius::SM)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .child(
            button_quiet(t, "‹", false)
                .key("marker-prev")
                .h(24.0)
                .px(space::XS + 2.0)
                .help("Previous marker")
                .help_keys(["["])
                .on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.jump_marker(false);
                    }
                }),
        )
        .child(icon(Glyph::Marker, t.warning))
        .child(
            text(count_text)
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text),
        )
        .child(
            button_quiet(t, "›", false)
                .key("marker-next")
                .h(24.0)
                .px(space::XS + 2.0)
                .help("Next marker")
                .help_keys(["]"])
                .on_press(|s: &mut S| {
                    if let Some(state) = s.edit_state_mut() {
                        state.jump_marker(true);
                    }
                }),
        )
}

/// Edit's `OUT` meter (Slice 8): the same green / amber / red bar Record draws, fed by
/// [`Output::take_peak`] so it shows what the monitor actually wrote.
fn output_meter(t: &Theme, state: &State) -> El {
    row()
        .items_center()
        .gap(space::SM)
        .child(
            text("OUT")
                .nowrap()
                .font(t.mono(11.0, 500.0))
                .color(t.text_muted),
        )
        .child(crate::record::segmented_meter_bar(
            t,
            state.output_peak,
            state.output_peak_hold,
            84.0,
            7.0,
        ))
}

/// The clip-gain control (EDT-19): a 120 pt rail from -24 to +12 dB, a mono readout and a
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
                            tx.wake_after(RENDER_POLL_INTERVAL);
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
                    tx.wake_after(RENDER_POLL_INTERVAL);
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
                        tx.wake_after(RENDER_POLL_INTERVAL);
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

/// The monitor mute control (EDT-17): a speaker that toggles with a click and shows the muted
/// state dimmed with a slash. Mute is monitor-only, so the waveform dims while playback and
/// export are untouched.
fn speaker_button<S: Host>(state: &State, t: &Theme) -> El {
    let muted = state.monitor_muted();
    let color = if muted { t.text_muted } else { t.text };
    let glyph = if muted {
        Glyph::SpeakerMuted
    } else {
        Glyph::Speaker
    };
    el().size(28.0, 28.0)
        .radius(radius::SM)
        .center()
        .fill(t.surface.alpha(0.0))
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .role("button")
        .label(if muted {
            "Unmute monitor"
        } else {
            "Mute monitor"
        })
        .help("Mute monitor")
        .help_keys(["M"])
        .child(icon(glyph, color))
        .on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.toggle_monitor();
            }
        })
}

/// The ink play/pause control (design: ink fill, paper glyph).
fn play_button<S: Host>(t: &Theme, playing: bool) -> El {
    let glyph = if playing { Glyph::Pause } else { Glyph::Play };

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
        .child(icon_at(glyph, t.canvas, 1.125))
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
        .child(
            button_with_icon(t, Glyph::Mic, "Back to Record", false)
                .on_press(|s: &mut S| s.leave_edit()),
        )
}

// --- Pure helpers (unit tested without a device) -------------------------------------------

/// Strip everything Windows cannot put in a file name (EXP-03): the reserved characters
/// `< > : " / \ | ? *`, control characters, and trailing dots or spaces. A reserved device
/// name gets a trailing `_` so the export can still be written. An all-invalid name is empty;
/// the action is disabled in that state.
pub fn sanitize_file_stem(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let reserved =
            matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control();
        if !reserved {
            out.push(ch);
        }
    }
    let trimmed = out.trim_end_matches(['.', ' ']).trim().to_owned();
    if is_reserved_device_name(&trimmed) {
        format!("{trimmed}_")
    } else {
        trimmed
    }
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM1..9` and `LPT1..9` are device names on Windows, not files.
fn is_reserved_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    let name = upper.split('.').next().unwrap_or("");
    matches!(name, "CON" | "PRN" | "AUX" | "NUL")
        || (name.len() == 4
            && (name.starts_with("COM") || name.starts_with("LPT"))
            && name.as_bytes()[3].is_ascii_digit()
            && name.as_bytes()[3] != b'0')
}

/// The extension the writer uses for `format`, without the dot.
pub fn export_extension(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Wav(_) => "wav",
        ExportFormat::Flac => "flac",
    }
}

/// The full file name for `stem` in `format`; empty when the sanitized stem is empty.
pub fn export_file_name(stem: &str, format: ExportFormat) -> String {
    let stem = sanitize_file_stem(stem);
    if stem.is_empty() {
        String::new()
    } else {
        format!("{stem}.{}", export_extension(format))
    }
}

/// The default export stem (EXP-03): the take's file stem plus ` cleaned`, sanitized.
pub fn default_export_stem(take_name: &str) -> String {
    let stem = Path::new(take_name)
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let stem = sanitize_file_stem(&stem);
    if stem.is_empty() {
        String::new()
    } else {
        format!("{stem} cleaned")
    }
}

/// The export folder (EXP-06): `AURA_EXPORT_DIR` when set, otherwise
/// `<profile>\Documents\Aura Recordings`. Splitting the inputs out keeps the resolution testable
/// without touching the environment. `05-decisions.md` says nothing about the path, so the
/// interaction spec wins.
pub fn resolve_export_dir(override_dir: Option<&OsStr>, profile: Option<&OsStr>) -> PathBuf {
    if let Some(dir) = override_dir.filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    let base = profile
        .filter(|value| !value.is_empty())
        .map_or_else(PathBuf::new, PathBuf::from);
    base.join("Documents").join("Aura Recordings")
}

/// The destination this process uses. Read once when the Edit screen opens.
///
/// `USERPROFILE` on Windows, `HOME` on Linux; both yield `<home>/Documents/Aura Recordings`.
fn export_dir() -> PathBuf {
    let override_dir = std::env::var_os(EXPORT_DIR_ENV);
    let profile = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    resolve_export_dir(override_dir.as_deref(), profile.as_deref())
}

/// Whether Export may run: a loaded take and a name with at least one usable character.
pub fn export_enabled(has_take: bool, raw_name: &str) -> bool {
    has_take && !sanitize_file_stem(raw_name).is_empty()
}

/// The progress line's text (EXP-09): a whole percentage and, once known, `M:SS left`.
pub fn format_export_progress(fraction: f32, eta_secs: Option<f64>) -> String {
    let percent = if fraction.is_finite() {
        (fraction.clamp(0.0, 1.0) * 100.0).round() as u32
    } else {
        0
    };
    match eta_secs.filter(|secs| secs.is_finite() && *secs >= 1.0) {
        Some(secs) => {
            let secs = secs.ceil() as u64;
            format!("Rendering {percent}% · {}:{:02} left", secs / 60, secs % 60)
        }
        None => format!("Rendering {percent}%"),
    }
}

/// Binary file sizes with one decimal where it helps.
fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let size = bytes as f64;
    if size >= GB {
        format!("{:.1} GB", size / GB)
    } else if size >= MB {
        format!("{:.1} MB", size / MB)
    } else if size >= KB {
        format!("{:.0} KB", size / KB)
    } else {
        format!("{bytes} B")
    }
}

/// The export sample rates the sheet offers, in Hz, ascending (Slice 10).
pub const EXPORT_SAMPLE_RATES: [u32; 3] = [44_100, 48_000, 96_000];

/// The offered export rate closest to `sample_rate`, so a 47 kHz take still offers 48 kHz.
pub fn closest_export_rate(sample_rate: u32) -> u32 {
    EXPORT_SAMPLE_RATES
        .into_iter()
        .min_by_key(|rate| rate.abs_diff(sample_rate))
        .unwrap_or(48_000)
}

/// Estimated file size for an export, in bytes (Slice 10, plan §7.4.3): the container header
/// plus the payload at the export rate, or FLAC's typical 55% of a 16-bit payload for voice.
pub fn estimate_export_bytes(
    frames: usize,
    channels: u16,
    sample_rate: u32,
    target_rate: u32,
    format: ExportFormat,
) -> u64 {
    let out_frames = scaled_len(frames, sample_rate.max(1), target_rate.max(1)) as u64;
    let channels = u64::from(channels.max(1));
    match format {
        ExportFormat::Wav(WavFormat::Pcm16) => 44 + out_frames * channels * 2,
        ExportFormat::Wav(WavFormat::F32) => 68 + out_frames * channels * 4,
        ExportFormat::Flac => out_frames * channels * 2 * 55 / 100,
    }
}

/// Format project markers as YouTube / podcast chapters (Slice 10): `MM:SS Label`, or
/// `H:MM:SS Label` once the take reaches an hour, one marker per line.
pub fn format_youtube_chapters(
    markers: &[Marker],
    sample_rate: u32,
    total_frames: usize,
) -> String {
    let rate = f64::from(sample_rate.max(1));
    let an_hour_or_longer = total_frames as f64 / rate >= 3_600.0;
    let mut lines = Vec::with_capacity(markers.len());
    for (index, marker) in markers.iter().enumerate() {
        let frame = marker.frame.min(total_frames);
        let secs = (frame as f64 / rate).floor() as u64;
        let (hours, minutes, seconds) = (secs / 3_600, (secs % 3_600) / 60, secs % 60);
        let stamp = if an_hour_or_longer {
            format!("{hours}:{minutes:02}:{seconds:02}")
        } else {
            format!("{minutes:02}:{seconds:02}")
        };
        let label = marker.label.trim();
        let label = if label.is_empty() {
            format!("Marker {}", index + 1)
        } else {
            label.to_owned()
        };
        lines.push(format!("{stamp} {label}"));
    }
    lines.join("\n")
}

/// Settings file storing the chosen output device ID (Slice 10).
const OUTPUT_DEVICE_FILE_NAME: &str = "output-device.txt";

/// The settings file beside `input-device.txt` and `theme.txt` (Slice 10).
fn output_device_file() -> PathBuf {
    aura_ai::config::settings_dir().join(OUTPUT_DEVICE_FILE_NAME)
}

/// The saved output device ID, trimmed; an empty file means the OS default.
fn load_saved_output_device_from(path: &Path) -> Option<String> {
    let id = std::fs::read_to_string(path).ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// Persist the chosen output device; the OS default (`None`) writes an empty file.
fn save_output_device_to(path: &Path, device_id: Option<&str>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, device_id.unwrap_or(""))
}

/// The first free name: `take.wav`, then `take (2).wav` (EXP-03's auto-suffix).
fn unique_export_path(dir: &Path, file_name: &str) -> PathBuf {
    let first = dir.join(file_name);
    if !first.exists() {
        return first;
    }
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let extension = path.extension().map_or_else(String::new, |extension| {
        extension.to_string_lossy().into_owned()
    });
    for suffix in 2..10_000u32 {
        let candidate = if extension.is_empty() {
            format!("{stem} ({suffix})")
        } else {
            format!("{stem} ({suffix}).{extension}")
        };
        let candidate = dir.join(candidate);
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

/// Render `project` on the calling thread: the edit list, mono peaks and the cached take (D-18).
/// Wrapped in `catch_unwind` so a panic becomes an error rather than killing the worker silently.
/// The project comes back too, so an opening worker can hand it to the Edit state without a clone.
fn render_project(project: Project) -> Result<(RenderedTake, Project), String> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // `render_shared_reporting` keeps the audio, shares the source when nothing was edited, and
        // names any backend that failed and was replaced by the embedded model (D-20).
        let report = project.render_shared_reporting();
        let take = rendered_take(report.wav, report.failures);
        (take, project)
    }));
    result.map_err(|payload| format!("Render worker panicked: {}", panic_payload_text(payload)))
}

/// Build a [`RenderedTake`] from a finished whole-take buffer.
fn rendered_take(rendered: Arc<Wav>, fallbacks: Vec<(&'static str, String)>) -> RenderedTake {
    let mono = mono_samples(&rendered);
    let loudness = measure_loudness(mono.as_ref(), rendered.sample_rate);
    RenderedTake {
        peaks: Peaks::build(mono.as_ref(), rendered.sample_rate),
        loudness,
        sample_rate: rendered.sample_rate,
        channels: rendered.channels,
        duration_secs: rendered.duration_secs(),
        rendered,
        fallbacks,
    }
}

/// Slice `window` (start..end frames) out of an interleaved take.
fn slice_wav(wav: &Wav, window: (usize, usize)) -> Wav {
    let channels = usize::from(wav.channels);
    let frames = wav.frames();
    let start = window.0.min(frames) * channels;
    let end = window.1.min(frames) * channels;
    Wav {
        sample_rate: wav.sample_rate,
        channels: wav.channels,
        samples: wav.samples[start..end].to_vec(),
    }
}

/// Start a D-18 render worker over `project`. The UI thread polls `finished` and takes the result;
/// it never joins, so a superseded job can finish quietly. A cancelled job may still run its render
/// (the DSP cannot be interrupted), but its outcome is ignored.
fn spawn_render(project: Project) -> Arc<RenderShared> {
    spawn_worker(move || render_project(project).map(|(take, _)| RenderOutcome::Take(take)))
}

/// Start a stacked Cleanup apply: one new pass over the current rendered take (CLN-10, D-24).
fn spawn_cleanup_apply(rendered: Arc<Wav>, settings: CleanupSettings) -> Arc<RenderShared> {
    spawn_worker(move || {
        let report = aura_doc::cleanup_wav(&rendered, settings);
        Ok(RenderOutcome::Take(rendered_take(
            Arc::new(report.wav),
            report.failures,
        )))
    })
}

/// What the Original half of the sample contributes to every preview render, memoised on the
/// window and the exact rendered take it was sliced from (CLN-13).
struct OriginalReadouts {
    window: (usize, usize),
    source: usize,
    wav: Wav,
    peaks: Peaks,
    loudness: Option<LoudnessMeasurement>,
}

/// Start a sampled Cleanup preview: only `window` is cleaned, and its Original and Cleaned halves
/// are packed into one audition buffer (CLN-08, D-18).
fn spawn_cleanup_preview(
    rendered: Arc<Wav>,
    settings: CleanupSettings,
    window: (usize, usize),
    stage_cache: Arc<Mutex<StageCache>>,
    original_cache: Arc<Mutex<Option<OriginalReadouts>>>,
) -> Arc<RenderShared> {
    spawn_worker_cancellable(move |cancel| {
        // Resolve `Auto` hum on the take's first 2 s, not on the sample, so the preview uses the
        // same mains frequency as the whole-take Apply (CLN-05, D-25).
        let mut settings = settings;
        if let Some(hum) = settings.de_hum.as_mut() {
            let probe = hum_probe(&rendered);
            hum.target = aura_dsp::resolve_hum_target(&probe, rendered.sample_rate, hum.target);
        }
        // The Original half never changes while the window and take are fixed, so its slice, peaks
        // and loudness are computed once and reused by every later render.
        let source = Arc::as_ptr(&rendered) as usize;
        let (original, original_peaks, original_loudness) = {
            let mut memo = original_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fresh = memo
                .as_ref()
                .is_none_or(|memo| memo.window != window || memo.source != source);
            if fresh {
                let wav = slice_wav(&rendered, window);
                let mono = mono_samples(&wav);
                *memo = Some(OriginalReadouts {
                    window,
                    source,
                    peaks: Peaks::build(mono.as_ref(), wav.sample_rate),
                    loudness: measure_loudness(mono.as_ref(), wav.sample_rate),
                    wav,
                });
            }
            let memo = memo.as_ref().expect("memo was just filled");
            (memo.wav.clone(), memo.peaks.clone(), memo.loudness)
        };
        // The stage cache re-runs only the stages from the first changed one, and gives up between
        // stages when a newer change supersedes this render (CLN-13, S1, S4).
        let report = {
            let mut cache = stage_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            aura_doc::cleanup_wav_staged(&original, settings, &mut cache, cancel)
                .map_err(|_| String::from("render cancelled"))?
        };
        // Removed is what the removing passes took out, one more subtraction per render (CLN-15).
        let removed = report.removed_wav(&original);
        let cleaned = report.cleaned;
        let half_frames = original.frames();
        let cleaned_mono = mono_samples(&cleaned);
        let cleaned_loudness = measure_loudness(cleaned_mono.as_ref(), cleaned.sample_rate);
        let mut samples =
            Vec::with_capacity(original.samples.len() * crate::cleanup_dock::SEGMENTS);
        samples.extend_from_slice(&original.samples);
        samples.extend_from_slice(&cleaned.samples);
        samples.extend_from_slice(&removed.samples);
        Ok(RenderOutcome::Preview(CleanupPreviewData {
            original_peaks,
            cleaned_peaks: Peaks::build(cleaned_mono.as_ref(), cleaned.sample_rate),
            audition: Wav {
                sample_rate: original.sample_rate,
                channels: original.channels,
                samples,
            },
            half_frames,
            original_loudness,
            cleaned_loudness,
        }))
    })
}

/// The first channel's first 2 s, for `Auto` de-hum resolution (CLN-05).
fn hum_probe(wav: &Wav) -> Vec<f32> {
    let channels = usize::from(wav.channels).max(1);
    let frames = wav
        .frames()
        .min((f64::from(wav.sample_rate) * 2.0).round() as usize);
    (0..frames)
        .map(|frame| wav.samples[frame * channels])
        .collect()
}

/// Run one render job on its own thread, catching a panic so it becomes an error outcome.
fn spawn_worker(
    job: impl FnOnce() -> Result<RenderOutcome, String> + Send + 'static,
) -> Arc<RenderShared> {
    spawn_worker_cancellable(move |_| job())
}

/// [`spawn_worker`] for a job that can stop early: it is handed the cancel flag, which a newer
/// request sets when it supersedes this job (CLN-13).
fn spawn_worker_cancellable(
    job: impl FnOnce(&AtomicBool) -> Result<RenderOutcome, String> + Send + 'static,
) -> Arc<RenderShared> {
    let shared = Arc::new(RenderShared::new());
    let worker = Arc::clone(&shared);
    std::thread::spawn(move || {
        let result = if worker.cancel.load(Ordering::Relaxed) {
            Err(String::from("render cancelled"))
        } else {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&worker.cancel)))
                .map_err(|payload| {
                    format!("Render worker panicked: {}", panic_payload_text(payload))
                })
                .and_then(|result| result)
        };
        *worker
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        worker.finished.store(true, Ordering::Release);
    });
    shared
}

/// Start an opening worker: read the take or project, render the edit list and build the peaks, all
/// off the UI thread (D-18). The window paints the opening page while it runs. `cancel` stops it
/// before the read and before the render.
fn spawn_opening(
    path: PathBuf,
    project_file: Option<PathBuf>,
    initial_markers: Vec<aura_doc::Marker>,
    silent: bool,
    cancel: Arc<AtomicBool>,
) -> Arc<OpenShared> {
    let shared = Arc::new(OpenShared::new());
    let worker = Arc::clone(&shared);
    let stopped = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let result = if stopped.load(Ordering::Relaxed) {
            Err(CANCELLED.to_owned())
        } else {
            open_take(path, project_file, initial_markers, silent, &cancel)
        };
        *worker
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        worker.finished.store(true, Ordering::Release);
    });
    shared
}

/// Start an import worker: copy a supported audio file into [`library::imports_dir`], then render
/// the project over the working WAV and build its peaks (D-18). Nothing is written beside the
/// original, and the original is only read.
fn spawn_import(origin: PathBuf, silent: bool, cancel: Arc<AtomicBool>) -> Arc<OpenShared> {
    let shared = Arc::new(OpenShared::new());
    let worker = Arc::clone(&shared);
    std::thread::spawn(move || {
        let result = import_take(origin, silent, &cancel);
        *worker
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        worker.finished.store(true, Ordering::Release);
    });
    shared
}

/// Import one audio file and render it on the import worker. A refused or unreadable file, or a
/// cancelled open, is the shell's `Err` with the real reason: the screen the person came from
/// comes back with it, so a failed import never replaces the take they were editing. The working
/// WAV lives under the imports folder, so nothing is ever autosaved beside the original.
fn import_take(origin: PathBuf, silent: bool, cancel: &AtomicBool) -> Result<Opened, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.to_owned());
    }
    let destination = library::imports_dir();
    let imported =
        aura_doc::import_audio(&origin, &destination).map_err(|error| error.to_string())?;
    // The person may have cancelled while the file decoded and wrote; that open leaves no
    // working file behind (D-18).
    if discard_cancelled_import(cancel, &imported) {
        return Err(CANCELLED.to_owned());
    }
    let name = imported
        .origin
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let project_file = imported.working_path.with_extension("aura");
    let working = imported.working_path.clone();
    let rendered = render_project(imported.project);
    // The person may have cancelled while it rendered; the result is never installed, so the
    // working WAV it wrote is removed (D-18).
    if cancel.load(Ordering::Relaxed) {
        discard_working_file(&working);
        return Err(CANCELLED.to_owned());
    }
    let (take, project) = match rendered {
        Ok(rendered) => rendered,
        // A render failure opens nothing, so the working WAV has no owner: remove it.
        Err(message) => {
            discard_working_file(&working);
            return Err(message);
        }
    };
    Ok(Opened::Take(Box::new(OpenedTake {
        path: imported.working_path,
        project_file,
        project,
        take,
        fresh_take: true,
        silent,
        notice: imported.notice,
        name,
    })))
}

/// Remove a working WAV an import wrote but will not open. Best effort: a file already gone, or
/// one another process holds, changes nothing the person can see.
fn discard_working_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Drop a working WAV an import had already written once the person cancelled the open (or a
/// newer open replaced it), so a cancelled import leaves no file behind. Returns whether it
/// discarded.
fn discard_cancelled_import(cancel: &AtomicBool, imported: &aura_doc::Imported) -> bool {
    if !cancel.load(Ordering::Relaxed) {
        return false;
    }
    discard_working_file(&imported.working_path);
    true
}

/// Load and render one take on the opening worker, mirroring the five outcomes of the old
/// synchronous open (D-18): a ready take, a WAV with a corrupt-project notice, an unreadable WAV
/// (an inline error State), a project-file load error, or an I/O read failure (also an inline
/// error State). `cancel` stops it before the render.
fn open_take(
    path: PathBuf,
    project_file: Option<PathBuf>,
    initial_markers: Vec<aura_doc::Marker>,
    silent: bool,
    cancel: &AtomicBool,
) -> Result<Opened, String> {
    match project_file {
        Some(project_file) => {
            let (project, source) =
                Project::load(&project_file).map_err(|error| error.to_string())?;
            // A reopened import keeps its original file name in the title; the project records it.
            let name = project_origin_name(&project);
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_owned());
            }
            let (take, project) = render_project(project)?;
            Ok(Opened::Take(Box::new(OpenedTake {
                path: source,
                project_file,
                project,
                take,
                fresh_take: false,
                silent,
                notice: None,
                name,
            })))
        }
        None => {
            // The cheap exists() check runs on the worker, so `begin` itself never touches disk.
            let target = autosave::project_path_for_take(&path);
            if !target.exists() {
                return open_wav(path, target, None, initial_markers, silent, cancel);
            }
            match Project::load(&target) {
                Ok((project, source)) => {
                    let name = project_origin_name(&project);
                    if cancel.load(Ordering::Relaxed) {
                        return Err(CANCELLED.to_owned());
                    }
                    let (take, project) = render_project(project)?;
                    Ok(Opened::Take(Box::new(OpenedTake {
                        path: source,
                        project_file: target,
                        project,
                        take,
                        fresh_take: false,
                        silent,
                        notice: None,
                        name,
                    })))
                }
                Err(error) => {
                    let notice = format!("Could not load {}: {error}", target.display());
                    open_wav(path, target, Some(notice), initial_markers, silent, cancel)
                }
            }
        }
    }
}

/// Read a WAV and render it on the opening worker. A `notice` means a corrupt adjacent project was
/// skipped; the WAV then opens without a pending autosave so it is not overwritten (MOD-04).
fn open_wav(
    path: PathBuf,
    project_file: PathBuf,
    notice: Option<String>,
    initial_markers: Vec<aura_doc::Marker>,
    silent: bool,
    cancel: &AtomicBool,
) -> Result<Opened, String> {
    let fresh_take = notice.is_none();
    match read_wav(&path) {
        Ok(wav) => {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_owned());
            }
            let project = Project::new(wav).with_markers(initial_markers);
            match render_project(project) {
                Ok((take, project)) => Ok(Opened::Take(Box::new(OpenedTake {
                    path,
                    project_file,
                    project,
                    take,
                    fresh_take,
                    silent,
                    notice,
                    name: None,
                }))),
                Err(message) => Ok(Opened::Unopened(UnopenedTake {
                    path,
                    project_file,
                    message,
                    silent,
                    notice,
                })),
            }
        }
        Err(error) => Ok(Opened::Unopened(UnopenedTake {
            path,
            project_file,
            message: error.to_string(),
            silent,
            notice,
        })),
    }
}

/// A `.aura` project path by extension, case-insensitive.
fn is_project_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("aura"))
}

/// The original file name a project records for an import, so a reopened import titles itself the
/// way the person knows it (`Voice Memo.flac`) rather than by its working WAV copy.
fn project_origin_name(project: &Project) -> Option<String> {
    project
        .origin()
        .and_then(|origin| origin.file_name())
        .map(|name| name.to_string_lossy().into_owned())
}

/// The file name the opening page and the toolbar show, or the full path when it has none.
fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Start the explicit model download worker (D-20). The worker fetches and verifies the pinned
/// model, reporting progress from real bytes; `Cancel` sets its flag and the downloader removes
/// the partial file. The body is caught with `catch_unwind`, so a panic still records an outcome
/// and the sheet cannot stay stuck in a running state.
fn spawn_model_download(model: &'static ModelDownload) -> Arc<ModelDownloadShared> {
    let shared = Arc::new(ModelDownloadShared::new());
    let worker = Arc::clone(&shared);
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            aura_ai::models::download(model, &worker.cancel, |progress| {
                let total = progress.total.unwrap_or(model.size_bytes).max(1);
                let fraction = progress.downloaded as f32 / total as f32;
                worker.set_progress(fraction.clamp(0.0, 1.0));
            })
        }));
        let outcome = match result {
            Ok(Ok(())) => ModelDownloadOutcome::Installed,
            Ok(Err(DownloadError::Cancelled)) => ModelDownloadOutcome::Cancelled,
            Ok(Err(error)) => ModelDownloadOutcome::Failed(error.to_string()),
            Err(payload) => ModelDownloadOutcome::Failed(format!(
                "Download worker panicked: {}",
                panic_payload_text(payload)
            )),
        };
        *worker
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
        worker.finished.store(true, Ordering::Release);
    });
    shared
}

/// Start the export worker over the editor's cached render. The worker only encodes; the
/// samples were rendered when the edit list last changed, so Cancel is live from the first
/// block and nothing heavy runs before the encoder's first cancellation check. The scope and
/// the target sample rate are applied here too, so a long resample never blocks the sheet
/// (Slice 10).
///
/// The body is caught with `catch_unwind`, so a panic still records an error outcome and the
/// sheet cannot stay stuck in `Running`. A panic hook prints the payload to stderr as usual.
fn spawn_export(
    rendered: Arc<Wav>,
    path: PathBuf,
    format: ExportFormat,
    loudness: Option<LoudnessTarget>,
    selection: Option<(usize, usize)>,
    target_rate: u32,
) -> Arc<ExportShared> {
    let shared = Arc::new(ExportShared::new());
    let worker = Arc::clone(&shared);
    std::thread::spawn(move || {
        let result = caught_outcome(|| {
            if worker.cancel.load(Ordering::Relaxed) {
                return Err(aura_io::IoError::Cancelled);
            }
            let wav = prepare_export_wav(&rendered, selection, target_rate, loudness);
            if worker.cancel.load(Ordering::Relaxed) {
                return Err(aura_io::IoError::Cancelled);
            }
            let mut progress = |fraction: f32| worker.set_progress(fraction);
            export(&path, &wav, format, &mut progress, &worker.cancel)
        });
        *worker
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        worker.finished.store(true, Ordering::Release);
    });
    shared
}

/// The WAV an export writes: `selection` of the rendered take (clamped to it), the sheet's
/// loudness target when one was chosen, and the sheet's target sample rate (Slice 10).
///
/// The scope is applied before loudness, so an excerpt is leveled as an excerpt rather than
/// inheriting a level measured from audio the file does not contain.
fn prepare_export_wav(
    wav: &Wav,
    selection: Option<(usize, usize)>,
    target_rate: u32,
    loudness: Option<LoudnessTarget>,
) -> Wav {
    let total = wav.frames();
    let scoped = match selection {
        Some((start, end)) => slice_wav(wav, (start.min(total), end.min(total))),
        None => wav.clone(),
    };
    let leveled = match loudness {
        Some(target) => normalize_wav_loudness(&scoped, target),
        None => scoped,
    };
    resample_wav_rate(leveled, target_rate)
}

/// Resample every channel of `wav` to `target_rate` with `aura_dsp`'s resampler; a matching
/// rate (or an empty take) comes back unchanged (Slice 10).
fn resample_wav_rate(wav: Wav, target_rate: u32) -> Wav {
    let channels = usize::from(wav.channels);
    if wav.sample_rate == target_rate || wav.sample_rate == 0 || target_rate == 0 || channels == 0 {
        return wav;
    }
    let frames = wav.frames();
    if frames == 0 {
        return Wav {
            sample_rate: target_rate,
            channels: wav.channels,
            samples: Vec::new(),
        };
    }
    let target_frames = scaled_len(frames, wav.sample_rate, target_rate);
    let mut samples = vec![0.0_f32; target_frames * channels];
    let mut channel_buf = Vec::with_capacity(frames);
    for channel in 0..channels {
        channel_buf.clear();
        for frame in 0..frames {
            channel_buf.push(wav.samples[frame * channels + channel]);
        }
        let resampled = resample_to(&channel_buf, target_frames);
        for (frame, sample) in resampled.into_iter().enumerate() {
            samples[frame * channels + channel] = sample;
        }
    }
    Wav {
        sample_rate: target_rate,
        channels: wav.channels,
        samples,
    }
}

/// Apply loudness normalization per channel for an Export loudness override (EXP-05, D-06).
fn normalize_wav_loudness(wav: &Wav, target: LoudnessTarget) -> Wav {
    let channels = usize::from(wav.channels);
    if channels == 0 || wav.samples.is_empty() {
        return wav.clone();
    }
    if channels == 1 {
        return Wav {
            sample_rate: wav.sample_rate,
            channels: 1,
            samples: normalize_loudness(&wav.samples, wav.sample_rate, target),
        };
    }
    let frames = wav.frames();
    let mut out = vec![0.0_f32; wav.samples.len()];
    let mut channel_buf = Vec::with_capacity(frames);
    for ch in 0..channels {
        channel_buf.clear();
        for frame in 0..frames {
            channel_buf.push(wav.samples[frame * channels + ch]);
        }
        let leveled = normalize_loudness(&channel_buf, wav.sample_rate, target);
        for (frame, sample) in leveled.into_iter().take(frames).enumerate() {
            out[frame * channels + ch] = sample;
        }
    }
    Wav {
        sample_rate: wav.sample_rate,
        channels: wav.channels,
        samples: out,
    }
}

/// Map the encoder's result or a caught panic to the sheet's outcome. Keeping this separate
/// makes the panic path testable without a real panicking export.
fn caught_outcome(
    body: impl FnOnce() -> Result<ExportReport, aura_io::IoError>,
) -> Result<ExportReport, ExportFailure> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(aura_io::IoError::Cancelled)) => Err(ExportFailure::Cancelled),
        Ok(Err(error)) => Err(ExportFailure::Message(error.to_string())),
        Err(payload) => Err(ExportFailure::Message(panic_message(payload))),
    }
}

/// The real message from a caught panic payload (`&str`, `String`, or an unknown type).
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    format!("Export worker panicked: {}", panic_payload_text(payload))
}

/// The human-readable part of a caught panic payload, without the worker's name.
fn panic_payload_text(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_owned())
}

/// Remove `<name>.<ext>.part` files left by a killed process. Only the export folder is swept,
/// and our writer is the only thing that creates that suffix there.
fn remove_stale_parts(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".part"))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Open the folder at `dir` in the platform file manager (EXP-10). Explorer on Windows, the
/// XDG desktop opener elsewhere. The spawn error is the real message, not a generic one.
fn open_in_explorer(dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    let (program, failure) = ("explorer.exe", "Explorer");
    #[cfg(not(windows))]
    let (program, failure) = ("xdg-open", "the file manager");

    std::process::Command::new(program)
        .arg(dir)
        .spawn()
        .map(|_child| ())
        .map_err(|error| format!("Could not open {failure}: {error}"))
}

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

/// The whole take as one selection (`Ctrl+A`), or `None` when the take has no frames so the
/// readout and actions stay disabled.
pub fn select_all(total_frames: usize) -> Option<Selection> {
    (total_frames > 0).then_some(Selection {
        start: 0,
        end: total_frames,
    })
}

/// The frames one playhead nudge covers: 10 ms, or 1 s with `Shift` (03 § Keyboard). At least
/// one frame so a low sample rate still moves; zero when no take is loaded.
pub fn nudge_step_frames(sample_rate: u32, one_second: bool) -> usize {
    if sample_rate == 0 {
        return 0;
    }
    let secs = if one_second { 1.0 } else { 0.010 };
    ((f64::from(sample_rate) * secs).round() as usize).max(1)
}

/// Move a playhead `step` frames, clamped to `0..=total_frames`.
pub fn nudge_position(position: usize, right: bool, step: usize, total_frames: usize) -> usize {
    let moved = if right {
        position.saturating_add(step)
    } else {
        position.saturating_sub(step)
    };
    moved.min(total_frames)
}

/// `I`: a selection whose in point is `at`, keeping the old out point when it lies after. A pair
/// that would invert (the old out is before `at`) collapses to an empty range at `at` instead of
/// panicking or silently normalizing into a backwards range.
pub fn selection_with_in(existing: Option<Selection>, at: usize, total_frames: usize) -> Selection {
    let at = at.min(total_frames);
    let end = existing.map_or(at, |selection| selection.end.min(total_frames));
    Selection {
        start: at,
        end: end.max(at),
    }
}

/// `O`: a selection whose out point is `at`, keeping the old in point when it lies before. A pair
/// that would invert collapses to an empty range at `at`.
pub fn selection_with_out(
    existing: Option<Selection>,
    at: usize,
    total_frames: usize,
) -> Selection {
    let at = at.min(total_frames);
    let start = existing.map_or(at, |selection| selection.start.min(at));
    Selection { start, end: at }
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

/// `0.0 dB`, `+3.0 dB` or `-6.5 dB` for the clip-gain readout.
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

/// dBFS to linear amplitude, e.g. -1.0 dBFS → 0.891.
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
    let (start, end, duration) = selection_stamps(start_secs, end_secs, zoom_percent);
    format!("Sel {start} – {end} ({duration} s)")
}

/// The narrow-window readout: `Sel 0:08.4–0:24.6 (16.2 s)`, the same stamps without the spaces
/// around the dash.
pub fn format_selection_readout_compact(
    start_secs: f64,
    end_secs: f64,
    zoom_percent: f64,
) -> String {
    let (start, end, duration) = selection_stamps(start_secs, end_secs, zoom_percent);
    format!("Sel {start}–{end} ({duration} s)")
}

/// The readout's three stamps at the precision its zoom calls for.
fn selection_stamps(start_secs: f64, end_secs: f64, zoom_percent: f64) -> (String, String, String) {
    let decimals = if zoom_percent > 200.0 { 3 } else { 1 };
    let start = format_stamp(start_secs, decimals);
    let end = format_stamp(end_secs, decimals);
    let duration = format_duration((end_secs - start_secs).max(0.0), decimals);
    (start, end, duration)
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
/// The absolute source path stored in a project file, so a moved folder still resolves.
fn absolute_source(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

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
    waveform_rects_for_view(
        peaks.sample_rate(),
        peaks.frames(),
        view,
        width,
        height,
        |start, end, columns| peaks.columns(start, end, columns),
    )
}

/// Shared waveform rectangle builder for any peak source (`Peaks` on Edit, `LivePeaks` on Record).
pub(crate) fn waveform_rects_for_view(
    sample_rate: u32,
    total_frames: usize,
    view: View,
    width: f32,
    height: f32,
    query_columns: impl FnOnce(usize, usize, usize) -> Vec<(f32, f32)>,
) -> Vec<[f32; 4]> {
    if !(width.is_finite() && width > 0.0) || !(height.is_finite() && height > 0.0) {
        return Vec::new();
    }
    let (start, end) = visible_frames(view, sample_rate, total_frames);
    if start >= end {
        return Vec::new();
    }
    let rate = f64::from(sample_rate);
    let x0 = view.time_to_x(start as f64 / rate, width);
    let x1 = view.time_to_x(end as f64 / rate, width);
    if x1 <= x0 {
        return Vec::new();
    }
    let columns = ((x1 - x0).round().max(1.0)) as usize;
    let data = query_columns(start, end, columns);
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
    waveform_shape_for_view(
        peaks.sample_rate(),
        peaks.frames(),
        view,
        width,
        height,
        ink,
        zero,
        |start, end, columns| peaks.columns(start, end, columns),
    )
}

/// Shared waveform `Shape` builder used by both Edit and Record.
#[allow(clippy::too_many_arguments)]
pub(crate) fn waveform_shape_for_view(
    sample_rate: u32,
    total_frames: usize,
    view: View,
    width: f32,
    height: f32,
    ink: Color,
    zero: Color,
    query_columns: impl FnOnce(usize, usize, usize) -> Vec<(f32, f32)>,
) -> Shape {
    let mut shape = Shape::new();
    if height.is_finite() && height > 0.0 {
        shape = shape.rect([0.0, height * 0.5 - 0.5, width, 1.0], zero);
    }
    for rect in waveform_rects_for_view(
        sample_rate,
        total_frames,
        view,
        width,
        height,
        query_columns,
    ) {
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
    fn export_names_strip_windows_reserved_characters() {
        assert_eq!(sanitize_file_stem(r#"a<b>c:d"e/f\g|h?i*j"#), "abcdefghij");
        assert_eq!(sanitize_file_stem("tab\tname"), "tabname");
        assert_eq!(sanitize_file_stem("  padded  "), "padded");
    }

    #[test]
    fn export_names_strip_trailing_dots_and_spaces() {
        assert_eq!(sanitize_file_stem("take..."), "take");
        assert_eq!(sanitize_file_stem("take. . "), "take");
        assert_eq!(sanitize_file_stem("take.5"), "take.5");
    }

    #[test]
    fn an_empty_or_all_invalid_name_is_empty() {
        assert_eq!(sanitize_file_stem(""), "");
        assert_eq!(sanitize_file_stem("..."), "");
        assert_eq!(sanitize_file_stem(r#"/\\:*?"<>|"#), "");
        assert_eq!(
            export_file_name("", ExportFormat::Wav(WavFormat::Pcm16)),
            ""
        );
        assert!(!export_enabled(true, "..."));
        assert!(!export_enabled(false, "take"));
    }

    #[test]
    fn export_extensions_follow_the_format() {
        assert_eq!(export_extension(ExportFormat::Wav(WavFormat::Pcm16)), "wav");
        assert_eq!(export_extension(ExportFormat::Wav(WavFormat::F32)), "wav");
        assert_eq!(export_extension(ExportFormat::Flac), "flac");
        assert_eq!(
            export_file_name("take", ExportFormat::Wav(WavFormat::F32)),
            "take.wav"
        );
        assert_eq!(export_file_name("take", ExportFormat::Flac), "take.flac");
    }

    #[test]
    fn the_default_name_is_the_take_stem_plus_cleaned() {
        assert_eq!(default_export_stem("take-0001.wav"), "take-0001 cleaned");
        assert_eq!(default_export_stem("my: take?.wav"), "my take cleaned");
        assert_eq!(default_export_stem("take"), "take cleaned");
        assert_eq!(default_export_stem(""), "");
    }

    #[test]
    fn the_destination_uses_the_env_override_or_documents() {
        let dir = resolve_export_dir(
            Some(OsStr::new(r"D:\Aura Out")),
            Some(OsStr::new(r"C:\Users\ada")),
        );
        assert_eq!(dir, PathBuf::from(r"D:\Aura Out"));

        let dir = resolve_export_dir(None, Some(OsStr::new(r"C:\Users\ada")));
        assert_eq!(
            dir,
            PathBuf::from(r"C:\Users\ada\Documents\Aura Recordings")
        );

        let dir = resolve_export_dir(Some(OsStr::new("")), Some(OsStr::new("")));
        assert_eq!(dir, PathBuf::from("Documents").join("Aura Recordings"));
    }

    #[test]
    fn export_is_enabled_only_with_a_take_and_a_usable_name() {
        assert!(export_enabled(true, "take"));
        assert!(export_enabled(true, "  take  "));
        assert!(!export_enabled(true, ""));
        assert!(!export_enabled(true, " \t "));
        assert!(!export_enabled(true, ".."));
        assert!(!export_enabled(false, "take"));
    }

    #[test]
    fn progress_text_rounds_and_clamps() {
        assert_eq!(format_export_progress(0.0, None), "Rendering 0%");
        assert_eq!(format_export_progress(0.426, None), "Rendering 43%");
        assert_eq!(format_export_progress(1.0, None), "Rendering 100%");
        assert_eq!(format_export_progress(2.0, None), "Rendering 100%");
        assert_eq!(format_export_progress(f32::NAN, None), "Rendering 0%");
        assert_eq!(
            format_export_progress(0.42, Some(18.0)),
            "Rendering 42% · 0:18 left"
        );
        assert_eq!(
            format_export_progress(0.5, Some(59.2)),
            "Rendering 50% · 1:00 left",
            "the estimate rounds up to a whole second"
        );
        assert_eq!(
            format_export_progress(0.5, Some(0.4)),
            "Rendering 50%",
            "under a second left shows no estimate"
        );
    }

    #[test]
    fn reserved_device_names_get_a_suffix() {
        assert_eq!(sanitize_file_stem("CON"), "CON_");
        assert_eq!(sanitize_file_stem("lpt1"), "lpt1_");
        assert_eq!(sanitize_file_stem("console"), "console");
    }

    #[test]
    fn a_picked_folder_becomes_the_next_export_destination() {
        let (mut state, take) = edit_state(vec![0.1; 8_000], 8_000, "export-dir");
        state.open_export();
        let picked = std::env::temp_dir().join("aura-ui-picked-folder");

        state.set_export_dir(picked.clone());

        assert_eq!(
            state.export_dir, picked,
            "later exports use the picked folder"
        );
        assert_eq!(
            state.export_path(),
            picked.join(state.export_file_name()),
            "the destination line and the write share one folder"
        );
        let _ = std::fs::remove_file(&take);
    }

    #[test]
    fn an_existing_export_name_auto_suffixes() {
        let dir = std::env::temp_dir().join(format!("aura-ui-export-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the directory");
        let first = dir.join("take.wav");
        std::fs::write(&first, b"x").expect("write the first file");

        assert_eq!(
            unique_export_path(&dir, "take.wav"),
            dir.join("take (2).wav")
        );
        assert_eq!(unique_export_path(&dir, "free.wav"), dir.join("free.wav"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn estimate_export_bytes_matches_wav_and_flac_shapes() {
        // One second of mono 48 kHz audio, exported at its own rate.
        assert_eq!(
            estimate_export_bytes(
                48_000,
                1,
                48_000,
                48_000,
                ExportFormat::Wav(WavFormat::Pcm16)
            ),
            44 + 48_000 * 2,
            "16-bit WAV is the 44-byte header plus two bytes a sample"
        );
        assert_eq!(
            estimate_export_bytes(48_000, 1, 48_000, 48_000, ExportFormat::Wav(WavFormat::F32)),
            68 + 48_000 * 4,
            "float WAV is the 68-byte header plus four bytes a sample"
        );
        assert_eq!(
            estimate_export_bytes(48_000, 1, 48_000, 48_000, ExportFormat::Flac),
            48_000 * 2 * 55 / 100,
            "FLAC is budgeted at 55% of the 16-bit payload"
        );
        // Doubling the rate doubles the payload; stereo doubles it again.
        assert_eq!(
            estimate_export_bytes(
                48_000,
                2,
                48_000,
                96_000,
                ExportFormat::Wav(WavFormat::Pcm16)
            ),
            44 + 96_000 * 2 * 2
        );
    }

    #[test]
    fn format_youtube_chapters_uses_mmss_and_switches_to_hmmss_over_one_hour() {
        let rate = 48_000;
        let markers = [
            Marker {
                frame: 0,
                label: "Intro".to_owned(),
            },
            Marker {
                frame: 48_000 * 75,
                label: "  Middle  ".to_owned(),
            },
            Marker {
                frame: 48_000 * 3_600,
                label: String::new(),
            },
        ];

        let short = format_youtube_chapters(&markers[..2], rate, 48_000 * 600);
        assert_eq!(
            short, "00:00 Intro\n01:15 Middle",
            "a take under an hour uses MM:SS, one marker per line, trimmed"
        );

        let long = format_youtube_chapters(&markers, rate, 48_000 * 7_200);
        assert_eq!(
            long, "0:00:00 Intro\n0:01:15 Middle\n1:00:00 Marker 3",
            "an hour or longer uses H:MM:SS, and a blank label falls back to its number"
        );
    }

    #[test]
    fn export_selection_only_and_resample_writes_expected_frame_count_and_rate() {
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.25; 48_000],
        };

        let whole = prepare_export_wav(&wav, None, 48_000, None);
        assert_eq!(whole.frames(), 48_000, "the whole take is unchanged");
        assert_eq!(whole.sample_rate, 48_000);
        assert_eq!(
            whole.samples, wav.samples,
            "a matching rate copies no samples"
        );

        // Half a second of take at double the rate is one second of 96 kHz audio.
        let excerpt = prepare_export_wav(&wav, Some((1_000, 1_500)), 96_000, None);
        assert_eq!(excerpt.frames(), 1_000, "500 frames become 1 000 at 96 kHz");
        assert_eq!(excerpt.sample_rate, 96_000);
        assert_eq!(excerpt.channels, 1);

        // A selection running past the take is clamped to it before resampling.
        let clamped = prepare_export_wav(&wav, Some((47_000, 99_000)), 48_000, None);
        assert_eq!(clamped.frames(), 1_000);
        assert_eq!(clamped.sample_rate, 48_000);
    }

    #[test]
    fn command_chords_match_both_rune_representations() {
        let command = rune::Mods {
            ctrl: true,
            cmd: true,
            ..Default::default()
        };
        assert!(is_command_key(
            &KeyEvent {
                key: Key::Command('e'),
                mods: command
            },
            'e'
        ));
        let ctrl_text = rune::Mods {
            ctrl: true,
            ..Default::default()
        };
        assert!(is_command_key(
            &KeyEvent {
                key: Key::Text("E".into()),
                mods: ctrl_text
            },
            'e'
        ));
        assert!(!is_command_key(
            &KeyEvent {
                key: Key::Text("e".into()),
                mods: Default::default()
            },
            'e'
        ));
        assert!(!is_command_key(
            &KeyEvent {
                key: Key::Command('z'),
                mods: command
            },
            'e'
        ));
    }

    #[test]
    fn the_worker_writes_the_export_and_reports_completion() {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-export-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the export directory");
        let path = dir.join("take.wav");

        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.25; 4_800],
        };
        let shared = spawn_export(
            Arc::new(wav),
            path.clone(),
            ExportFormat::Wav(WavFormat::Pcm16),
            None,
            None,
            48_000,
        );

        let mut waited = 0;
        while !shared.is_finished() && waited < 500 {
            std::thread::sleep(Duration::from_millis(10));
            waited += 1;
        }
        assert!(shared.is_finished(), "the worker must finish");
        let report = match shared.take_outcome() {
            Some(Ok(report)) => report,
            Some(Err(ExportFailure::Message(message))) => panic!("export failed: {message}"),
            Some(Err(ExportFailure::Cancelled)) => panic!("export was cancelled"),
            None => panic!("the worker finished without an outcome"),
        };
        assert_eq!(report.bytes, 44 + 4_800 * 2, "16-bit mono WAV size");
        assert!(path.exists(), "the finished file exists");
        assert_eq!(
            shared.progress(),
            1.0,
            "the final 1.0 is reported after the rename"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panicking_worker_becomes_an_error_outcome() {
        let outcome = caught_outcome(|| panic!("worker exploded"));
        match outcome {
            Err(ExportFailure::Message(message)) => {
                assert!(message.contains("panicked"), "{message}");
                assert!(message.contains("worker exploded"), "{message}");
            }
            _ => panic!("a panic must become an error outcome"),
        }
    }

    #[test]
    fn a_finished_worker_with_an_error_closes_the_running_sheet() {
        use aura_io::{WavFormat, write_wav};

        let dir = std::env::temp_dir().join(format!("aura-ui-export-error-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the directory");
        let take = dir.join("take.wav");
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.1; 4_800],
        };
        write_wav(&take, &wav, WavFormat::Pcm16).expect("write the take");

        let mut state = State::open(&take, true);
        state.open_export();
        let shared = Arc::new(ExportShared::new());
        *shared
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Err(ExportFailure::Message("encoder exploded".to_owned())));
        shared.finished.store(true, Ordering::Release);
        state.export_phase = ExportPhase::Running(ExportRun {
            shared,
            path: dir.join("out.wav"),
            started: 0.0,
            eta_secs: None,
        });

        assert!(state.finish_export(), "the finished worker is taken once");
        match &state.export_phase {
            ExportPhase::Failed(message) => assert_eq!(message, "encoder exploded"),
            _ => panic!("the sheet must land on the error state"),
        }
        state.close_export();
        assert!(!state.export_open, "error no longer blocks closing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_mid_export_removes_the_partial_file() {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-export-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the directory");
        let path = dir.join("take.flac");
        let part = dir.join("take.flac.part");

        // FLAC of ten seconds is slow enough to observe progress and cancel while encoding.
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.2; 480_000],
        };
        let shared = spawn_export(
            Arc::new(wav),
            path.clone(),
            ExportFormat::Flac,
            None,
            None,
            48_000,
        );

        let mut cancelled = false;
        for _ in 0..5_000 {
            let progress = shared.progress();
            if shared.is_finished() {
                break;
            }
            if progress > 0.0 && progress < 1.0 {
                shared.request_cancel();
                cancelled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(cancelled, "the export must be running to cancel it");

        for _ in 0..5_000 {
            if shared.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(shared.is_finished(), "the cancelled worker must end");
        match shared.take_outcome() {
            Some(Err(ExportFailure::Cancelled)) => {}
            Some(Err(ExportFailure::Message(message))) => panic!("export failed: {message}"),
            Some(Ok(_)) => panic!("the export finished before the cancel"),
            None => panic!("the worker finished without an outcome"),
        }
        assert!(!path.exists(), "a cancelled export writes no file");
        assert!(!part.exists(), "the partial file is removed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_part_files_are_removed_at_start() {
        let dir = std::env::temp_dir().join(format!("aura-ui-export-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the directory");
        let stale = dir.join("take.wav.part");
        let keep = dir.join("keep.wav");
        std::fs::write(&stale, b"half").expect("write the stale part");
        std::fs::write(&keep, b"done").expect("write the finished file");

        remove_stale_parts(&dir);
        assert!(!stale.exists(), "the stale partial file is gone");
        assert!(keep.exists(), "finished exports are untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }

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

    // --- D-18: opening a take off the UI thread --------------------------------------------

    #[test]
    fn opening_a_take_returns_immediately_and_settles_to_edit() {
        // A 90 s 48 kHz take is large enough that a synchronous open would visibly stall the window.
        let (path, _) = write_test_take(vec![0.1; 48_000 * 90], 48_000, "opening-background");
        let _ = std::fs::remove_file(path.with_extension("aura"));

        let started = Instant::now();
        let mut opening = Opening::begin_take(&path, true);
        let elapsed = started.elapsed();
        eprintln!("Opening::begin returned in {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(50),
            "Opening::begin must not block the window; it took {elapsed:?}"
        );
        assert!(
            opening.poll().is_none(),
            "the worker is still rendering right after begin"
        );
        assert_eq!(
            opening.file_name(),
            path.file_name().unwrap().to_string_lossy(),
            "the opening page shows the take's file name"
        );

        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("the take must open: {error}"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(state.sample_rate, 48_000);
        assert!(
            (state.duration_secs - 90.0).abs() < 0.01,
            "the whole take is loaded, got {} s",
            state.duration_secs
        );
        assert!(state.peaks().is_some(), "peaks were built on the worker");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_corrupt_project_still_opens_the_wav_with_a_notice() {
        let (path, _) = write_test_take(vec![0.1; 8_000], 8_000, "corrupt-opening");
        let target = path.with_extension("aura");
        std::fs::write(&target, b"not a project").expect("write the corrupt project");

        let mut opening = Opening::begin_take(&path, true);
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("a corrupt project still opens the WAV: {error}"),
            None => panic!("the opening must settle"),
        };
        assert!(
            state
                .notice()
                .is_some_and(|note| note.contains("Could not load")),
            "the real load error is shown inline"
        );
        assert_eq!(state.project_edits_len(), 0, "the WAV opens with no edits");
        assert!(state.loaded.is_ok(), "the WAV itself still opens");

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_source_is_an_error_state() {
        let path = std::env::temp_dir().join(format!(
            "aura-ui-opening-missing-{}.wav",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("aura"));

        let mut opening = Opening::begin_take(&path, true);
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => {
                panic!("a missing take is an inline error, not a shell error: {error}")
            }
            None => panic!("the opening must settle"),
        };
        let message = match &state.loaded {
            Err(message) => message,
            Ok(_) => panic!("a missing file must not load"),
        };
        assert!(!message.is_empty(), "the real message is kept");
        assert_eq!(state.duration_secs, 0.0);
    }

    #[test]
    fn begin_take_still_opens_a_take_in_place() {
        let (path, _) = write_test_take(vec![0.1; 800], 8_000, "in-place");
        let _ = std::fs::remove_file(path.with_extension("aura"));

        let mut opening = Opening::begin_take(&path, true);
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("the take must open in place: {error}"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(
            state.file_name(),
            path.file_name().unwrap().to_string_lossy(),
            "the title is the take's own name"
        );
        assert_eq!(
            state.path(),
            path.as_path(),
            "begin_take never imports, so the path stays the take"
        );
        assert!(state.loaded.is_ok(), "the take itself opened");
        drop(state);

        let _ = std::fs::remove_file(path.with_extension("aura"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn opening_an_unsupported_file_is_a_shell_error_without_touching_disk() {
        let dir = std::env::temp_dir().join(format!("aura-ui-unsupported-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let path = dir.join("notes.txt");
        std::fs::write(&path, b"not audio").expect("write the notes");

        let mut opening = Opening::begin(&path, true);
        let error = match opening.settle() {
            Some(Err(error)) => error,
            Some(Ok(_)) => panic!("an unsupported file must not open an editor"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(
            error,
            format!(
                "Could not open {}: Aura opens WAV, FLAC, MP3 and .aura projects.",
                path.display()
            ),
            "the shell restores the screen it came from with the reason"
        );
        assert!(
            !dir.join("notes.aura").exists(),
            "nothing is autosaved beside the dropped file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_audio_file_with_an_adjacent_project_reopens_its_edits_in_place() {
        use aura_io::{WavFormat, write_wav};

        let dir =
            std::env::temp_dir().join(format!("aura-ui-adjacent-begin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let path = dir.join("take-0001.wav");
        let wav = Wav {
            sample_rate: 8_000,
            channels: 1,
            samples: vec![0.1; 800],
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the take");
        let target = path.with_extension("aura");
        let mut project = Project::new(wav);
        project.push(Edit::FadeIn {
            range: Range::new(0, 200),
        });
        project
            .save(&target, &path)
            .expect("save the adjacent project");

        let mut opening = Opening::begin(&path, true);
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("the adjacent project must open: {error}"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(
            state.project_edits_len(),
            1,
            "the adjacent project's edit list wins over a fresh import"
        );
        assert_eq!(
            state.path(),
            path.as_path(),
            "the take opens in place, not as a working copy"
        );
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("read the test folder")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["take-0001.aura".to_owned(), "take-0001.wav".to_owned()],
            "the import did not run"
        );
        drop(state);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_adjacent_project_on_begin_falls_back_to_the_wav_with_an_inline_notice() {
        use aura_io::{WavFormat, write_wav};

        let dir =
            std::env::temp_dir().join(format!("aura-ui-adjacent-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let path = dir.join("take-0001.wav");
        write_wav(
            &path,
            &Wav {
                sample_rate: 8_000,
                channels: 1,
                samples: vec![0.1; 800],
            },
            WavFormat::Pcm16,
        )
        .expect("write the take");
        std::fs::write(path.with_extension("aura"), b"not a project")
            .expect("write the corrupt project");

        let mut opening = Opening::begin(&path, true);
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => {
                panic!("a corrupt project is an inline notice, not a shell error: {error}")
            }
            None => panic!("the opening must settle"),
        };
        assert!(
            state
                .notice()
                .is_some_and(|notice| notice.contains("Could not load")),
            "the notice says the project could not be loaded, got {:?}",
            state.notice()
        );
        assert_eq!(
            state.path(),
            path.as_path(),
            "the WAV opens in place, not as a working copy"
        );
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("read the test folder")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["take-0001.aura".to_owned(), "take-0001.wav".to_owned()],
            "no working copy was made; the corrupt project was left as it was"
        );
        drop(state);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_a_take_keeps_one_copy_of_its_audio_until_it_is_edited() {
        // Slice 17: the cached take of an unedited project is the project's own source, so a long
        // take is not held twice just by being open.
        let (_take, wav) = write_test_take(vec![0.1; 800], 8_000, "one-copy");
        let (rendered, mut project) = render_project(Project::new(wav)).expect("render the take");
        assert!(Arc::ptr_eq(&rendered.rendered, project.source_arc()));

        // An edit renders into a new buffer and leaves the source alone.
        project.push(Edit::Gain {
            range: aura_doc::Range::new(0, 400),
            db: 6.0,
        });
        let (edited, project) = render_project(project).expect("render the edit");
        assert!(!Arc::ptr_eq(&edited.rendered, project.source_arc()));
    }

    #[test]
    fn an_import_title_is_the_original_name_while_the_path_is_the_working_wav() {
        let (take, wav) = write_test_take(vec![0.1; 800], 8_000, "import-name");
        let (rendered, project) = render_project(Project::new(wav)).expect("render the take");
        let dir = std::env::temp_dir().join(format!("aura-ui-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let working = dir.join("voice.wav");

        let state = State::from_opened(OpenedTake {
            path: working.clone(),
            project_file: working.with_extension("aura"),
            project,
            take: rendered,
            fresh_take: true,
            silent: true,
            notice: None,
            name: Some("voice.flac".to_owned()),
        });
        assert_eq!(
            state.file_name(),
            "voice.flac",
            "the title is the original name"
        );
        assert_eq!(
            state.path(),
            working.as_path(),
            "the take is the working WAV"
        );
        assert!(
            state
                .path()
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("wav")),
            "an import edits a WAV copy"
        );
        drop(state);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&take);
    }

    #[test]
    fn a_reopened_import_titles_itself_with_its_original_file_name() {
        use aura_io::{WavFormat, write_wav};

        let dir =
            std::env::temp_dir().join(format!("aura-ui-reopen-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let working = dir.join("voice memo.wav");
        let wav = Wav {
            sample_rate: 8_000,
            channels: 1,
            samples: vec![0.1; 800],
        };
        write_wav(&working, &wav, WavFormat::Pcm16).expect("write the working WAV");
        let project_file = dir.join("voice memo.aura");
        Project::new(wav)
            .with_origin(PathBuf::from(r"C:\music\voice memo.flac"))
            .save(&project_file, &working)
            .expect("save the import's project");

        let mut opening = Opening::begin_project(&project_file, true);
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("the import's project must open: {error}"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(
            state.file_name(),
            "voice memo.flac",
            "a reopened import keeps the original file name"
        );
        assert_eq!(
            state.path(),
            working.as_path(),
            "the take is the working WAV copy"
        );
        drop(state);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_or_late_import_removes_its_working_file() {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-discard-working-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let working = dir.join("voice memo.wav");
        std::fs::write(&working, b"a working copy").expect("write the working file");

        discard_working_file(&working);
        assert!(
            !working.exists(),
            "a render failure or a late cancel leaves no working copy"
        );
        // A file already gone is best effort, never a panic.
        discard_working_file(&working);
        assert!(!working.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_import_discards_the_working_file_it_wrote() {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-cancelled-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        let working = dir.join("voice memo.wav");
        std::fs::write(&working, b"a working copy").expect("write the working file");
        let imported = aura_doc::Imported {
            project: Project::new(Wav {
                sample_rate: 48_000,
                channels: 1,
                samples: vec![0.0; 48],
            }),
            working_path: working.clone(),
            origin: PathBuf::from(r"C:\music\voice memo.flac"),
            notice: None,
        };

        let cancelled = AtomicBool::new(true);
        assert!(
            discard_cancelled_import(&cancelled, &imported),
            "a cancelled import discards what it wrote"
        );
        assert!(!working.exists(), "the working copy is gone");

        std::fs::write(&working, b"a working copy").expect("write the working file again");
        let running = AtomicBool::new(false);
        assert!(
            !discard_cancelled_import(&running, &imported),
            "an import still running keeps its file"
        );
        assert!(working.exists(), "the working copy stays");

        let _ = std::fs::remove_dir_all(&dir);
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

        // The narrow bar keeps the same values and precision without the dash spacing.
        assert_eq!(
            format_selection_readout_compact(8.4, 24.6, 100.0),
            "Sel 0:08.4–0:24.6 (16.2 s)"
        );
        assert_eq!(
            format_selection_readout_compact(8.4, 24.6, 400.0),
            "Sel 0:08.400–0:24.600 (16.200 s)"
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
    ///
    /// A project a previous run autosaved beside the same pid-and-label path is removed first:
    /// `State::open` reopens an adjacent `.aura`, so a recycled pid would otherwise start the test
    /// from last run's edit list.
    fn edit_state(samples: Vec<f32>, rate: u32, label: &str) -> (State, PathBuf) {
        use aura_io::{WavFormat, write_wav};

        let path =
            std::env::temp_dir().join(format!("aura-ui-s7c-{label}-{}.wav", std::process::id()));
        let _ = std::fs::remove_file(path.with_extension("aura"));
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
        state.settle_render();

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
        state.settle_render();
        assert!((state.duration_secs - 30.0).abs() < 1e-9);
        assert_eq!(state.take_frames(), 8_000 * 30);
        assert_eq!(
            rendered_samples(&state),
            before,
            "undo restores the samples"
        );

        assert!(state.redo_step());
        state.settle_render();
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
        state.settle_render();
        assert_eq!(state.take_frames(), total - 4_000, "Delete removes time");
        assert!(state.selection.is_none());

        assert!(state.undo_step());
        state.settle_render();
        assert_eq!(state.take_frames(), total);
        assert_eq!(rendered_samples(&state), original, "delete undo is exact");

        state.selection = Some(Selection::new(4_000, 8_000, total));
        let message = state
            .apply_action(EditAction::Silence)
            .expect("silence runs");
        assert_eq!(message, "Silenced 0.5 s");
        state.settle_render();
        assert_eq!(state.take_frames(), total, "Silence keeps time");
        assert_eq!(
            state.selection,
            Some(Selection::new(4_000, 8_000, total)),
            "Silence keeps the selection (EDT-26)"
        );
        let samples = rendered_samples(&state);
        // Slice 9: both edges ramp over 5 ms (40 frames at 8 kHz), so the interior is
        // exactly zero and each seam is click-free rather than a hard cut.
        let fade = 8_000 * 5 / 1_000;
        assert!(
            samples[4_000 + fade..8_000 - fade]
                .iter()
                .all(|sample| *sample == 0.0),
            "the silenced interior is exactly zero"
        );
        assert!(samples[..4_000].iter().any(|sample| *sample != 0.0));
        let max_step = samples[3_990..8_010]
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_step < 0.03,
            "both silence edges should be click-free (< 0.03), got {max_step}"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clip_gain_clamps_rounds_and_nudges() {
        assert_eq!(clamp_gain_db(20.0), GAIN_MAX_DB);
        assert_eq!(clamp_gain_db(-30.0), GAIN_MIN_DB);
        assert_eq!(clamp_gain_db(3.128), 3.1);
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
        assert_eq!(gain_from_fraction(0.5), -6.0, "the middle is -6 dB");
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
        state.settle_render();
        assert_eq!(rendered_samples(&state), original, "gain undo is exact");
        assert_eq!(state.gain_db, 0.0, "the whole-take readout returns to 0");
        assert!(state.redo_step());
        state.settle_render();
        assert_eq!(rendered_samples(&state), gained, "gain redo is exact");
        assert_eq!(state.gain_db, 6.0);
        assert!(state.undo_step());
        state.settle_render();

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
        state.settle_render();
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
        state.settle_render();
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
        state.settle_render();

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
        state.settle_render();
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
        state.settle_render();
        assert_eq!(state.take_frames(), total);

        let _ = std::fs::remove_file(&path);
    }

    // --- S9b: the Cleanup sheet (CLN-01..CLN-11) -----------------------------------------

    #[test]
    fn cleanup_defaults_match_the_spec() {
        let draft = CleanupDraft::default();
        assert!(!draft.any_on(), "the sheet opens with nothing on");
        assert_eq!(draft.noise_db, -18.0);
        assert_eq!(draft.hum_target, HumTarget::Auto);
        assert_eq!(draft.hum_harmonics, 3);
        assert_eq!(draft.hum_amount, 100.0);
        assert_eq!(draft.deess_center_hz, 4_500.0);
        assert_eq!(draft.deess_amount, 40.0);
        assert!(draft.to_settings().is_empty());
    }

    #[test]
    fn toggling_a_pass_keeps_its_parameters_for_the_next_toggle() {
        let mut draft = CleanupDraft {
            noise_on: true,
            noise_db: -27.0,
            ..CleanupDraft::default()
        };
        draft.set_pass(CleanupPass::Noise, false);
        assert!(!draft.noise_on);
        assert_eq!(draft.noise_db, -27.0, "the amount survives an off toggle");
        draft.set_pass(CleanupPass::Noise, true);
        assert_eq!(draft.to_settings().noise_removal, Some(-27.0));
    }

    #[test]
    fn apply_needs_a_pass_on_and_a_second_pass_is_allowed() {
        assert!(
            !cleanup_apply_enabled(CleanupDraft::default()),
            "nothing on never enables Apply"
        );

        let mut draft = CleanupDraft::default();
        draft.set_pass(CleanupPass::Hum, true);
        assert!(cleanup_apply_enabled(draft));
        assert!(
            cleanup_apply_enabled(draft),
            "unchanged settings are still a valid second pass (D-24)"
        );
    }

    #[test]
    fn the_draft_maps_to_cleanup_settings() {
        let draft = CleanupDraft {
            noise_on: true,
            noise_db: -22.0,
            hum_on: true,
            hum_target: HumTarget::Hz60,
            hum_harmonics: 4,
            hum_amount: 100.0,
            deess_on: true,
            deess_center_hz: 6_500.0,
            deess_amount: 55.0,
            leveler_on: true,
            leveler_amount: 60.0,
            loudness_on: true,
            loudness_target: LoudnessTarget::Lufs14,
            ..CleanupDraft::default()
        };
        let settings = draft.to_settings();
        assert_eq!(settings.noise_removal, Some(-22.0));
        assert_eq!(
            settings.de_hum,
            Some(DeHumSettings {
                target: HumTarget::Hz60,
                harmonics: 4,
                amount: 100.0,
            })
        );
        assert_eq!(
            settings.de_ess,
            Some(DeEssSettings {
                center_hz: 6_500.0,
                amount: 55.0,
            })
        );
        assert_eq!(settings.leveler, Some(LevelerSettings { amount: 60.0 }));
        assert_eq!(settings.loudness, Some(LoudnessTarget::Lufs14));

        let all_off = CleanupDraft {
            noise_on: false,
            hum_on: false,
            deess_on: false,
            leveler_on: false,
            loudness_on: false,
            ..draft
        };
        assert!(all_off.to_settings().is_empty());
    }

    #[test]
    fn applied_settings_load_back_into_the_sheet() {
        let draft = CleanupDraft {
            noise_on: true,
            noise_db: -12.0,
            hum_on: true,
            hum_target: HumTarget::Hz50,
            hum_harmonics: 2,
            hum_amount: 80.0,
            deess_on: true,
            deess_center_hz: 7_000.0,
            deess_amount: 30.0,
            leveler_on: true,
            leveler_amount: 55.0,
            loudness_on: true,
            loudness_target: LoudnessTarget::Lufs23,
            ..CleanupDraft::default()
        };
        assert_eq!(CleanupDraft::from_settings(draft.to_settings()), draft);
    }

    #[test]
    fn cleanup_presets_populate_expected_draft_values() {
        // Plan §6.4.1, exact values.
        let podcast = CleanupPreset::Podcast.draft();
        assert!(podcast.high_pass_on && podcast.noise_on);
        assert_eq!(podcast.high_pass_hz, 80.0);
        assert_eq!(podcast.noise_db, -18.0);
        assert!(!podcast.hum_on && !podcast.deess_on);
        assert!(podcast.tone_on);
        assert_eq!(
            (
                podcast.tone_warmth_db,
                podcast.tone_presence_db,
                podcast.tone_air_db
            ),
            (2.0, 3.0, 1.0)
        );
        assert!(podcast.leveler_on && podcast.loudness_on);
        assert_eq!(podcast.leveler_amount, 40.0);
        assert_eq!(podcast.loudness_target, LoudnessTarget::Lufs16);

        let voiceover = CleanupPreset::Voiceover.draft();
        assert!(voiceover.high_pass_on && voiceover.noise_on && voiceover.deess_on);
        assert_eq!(voiceover.high_pass_hz, 80.0);
        assert_eq!(voiceover.noise_db, -12.0);
        assert!(!voiceover.hum_on);
        assert_eq!(voiceover.deess_center_hz, 6_500.0);
        assert_eq!(voiceover.deess_amount, 35.0);
        assert!(voiceover.tone_on);
        assert_eq!(
            (
                voiceover.tone_warmth_db,
                voiceover.tone_presence_db,
                voiceover.tone_air_db
            ),
            (1.0, 2.0, 2.0)
        );
        assert!(voiceover.leveler_on && voiceover.loudness_on);
        assert_eq!(voiceover.leveler_amount, 30.0);
        assert_eq!(voiceover.loudness_target, LoudnessTarget::Lufs16);

        let interview = CleanupPreset::Interview.draft();
        assert!(interview.high_pass_on && interview.noise_on && interview.hum_on);
        assert_eq!(interview.high_pass_hz, 100.0);
        assert_eq!(interview.noise_db, -24.0);
        assert_eq!(interview.hum_target, HumTarget::Auto);
        assert!(!interview.deess_on);
        assert!(interview.tone_on);
        assert_eq!(
            (
                interview.tone_warmth_db,
                interview.tone_presence_db,
                interview.tone_air_db
            ),
            (0.0, 3.0, 0.0)
        );
        assert!(interview.leveler_on && interview.loudness_on);
        assert_eq!(interview.leveler_amount, 60.0);
        assert_eq!(interview.loudness_target, LoudnessTarget::Lufs16);

        let clean_room = CleanupPreset::CleanRoom.draft();
        assert!(clean_room.high_pass_on && clean_room.noise_on);
        assert_eq!(clean_room.high_pass_hz, 60.0);
        assert_eq!(clean_room.noise_db, -14.0);
        assert!(!clean_room.hum_on && !clean_room.deess_on);
        assert!(!clean_room.tone_on, "Clean Room leaves the tone flat");
        assert!(!clean_room.leveler_on);
        assert!(clean_room.loudness_on);
        assert_eq!(clean_room.loudness_target, LoudnessTarget::Lufs23);

        // Every preset is applicable, and the cleaned settings carry both new rows.
        for preset in CleanupPreset::ALL {
            let settings = preset.draft().to_settings();
            assert!(!settings.is_empty(), "{preset:?} must be applicable");
            assert_eq!(settings.high_pass_hz, Some(preset.draft().high_pass_hz));
        }

        // The sheet's one-click wiring replaces the whole draft and mirrors Export's loudness.
        let (mut state, path) = edit_state(vec![0.1; 2_000], 8_000, "cleanup-preset");
        state.open_cleanup();
        state.apply_cleanup_preset(CleanupPreset::CleanRoom);
        assert_eq!(state.cleanup_draft, CleanupPreset::CleanRoom.draft());
        assert!(state.cleanup_can_apply());
        assert_eq!(state.export_loudness, Some(LoudnessTarget::Lufs23));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn export_and_cleanup_share_the_loudness_target() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "loudness-mirror");
        assert_eq!(state.export_loudness, None);
        assert!(!state.cleanup_draft.loudness_on);

        state.set_export_loudness(Some(LoudnessTarget::Lufs14));
        assert_eq!(state.export_loudness, Some(LoudnessTarget::Lufs14));
        assert!(state.cleanup_draft.loudness_on);
        assert_eq!(state.cleanup_draft.loudness_target, LoudnessTarget::Lufs14);

        state.open_cleanup();
        assert!(
            state.cleanup_draft.loudness_on,
            "opening Cleanup keeps the loudness target chosen in Export"
        );
        assert_eq!(state.cleanup_draft.loudness_target, LoudnessTarget::Lufs14);

        state.set_cleanup_pass(CleanupPass::Loudness, false);
        assert_eq!(state.export_loudness, None);

        assert_eq!(format_lufs(-16.0), "−16.0 LUFS");
        assert_eq!(format_lufs(0.0), "0.0 LUFS");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn divider_snaps_to_the_ends_and_resets_to_the_middle() {
        assert_eq!(snap_divider(0.5), 0.5);
        assert_eq!(snap_divider(0.01), 0.0);
        assert_eq!(snap_divider(0.0), 0.0);
        assert_eq!(snap_divider(0.99), 1.0);
        assert_eq!(snap_divider(f32::NAN), 0.5);
        assert_eq!(divider_from_x(0.0, 300.0), 0.0);
        assert_eq!(divider_from_x(300.0, 300.0), 1.0);
        assert_eq!(divider_from_x(150.0, 300.0), 0.5);
        assert_eq!(divider_from_x(298.0, 300.0), 1.0);
        assert_eq!(divider_labels(0.0), (0, 100));
        assert_eq!(divider_labels(0.5), (50, 50));
        assert_eq!(divider_labels(1.0), (100, 0));
    }

    fn dock_key(text: &str) -> KeyEvent {
        KeyEvent {
            key: Key::Text(text.into()),
            mods: Default::default(),
        }
    }

    fn named_key(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            mods: Default::default(),
        }
    }

    #[test]
    fn esc_order_menus_then_fine_tune_then_dock() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-esc");
        let mut tx = Tx::default();
        let esc = named_key(Key::Escape);
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.cleanup_fine_open = true;
        state.cleanup_preset_menu = true;

        assert!(on_key(&mut state, &esc, &mut tx));
        assert!(!state.cleanup_preset_menu, "the preset menu goes first");
        assert!(state.cleanup_fine_open && state.cleanup_open);

        state.model_menu_open = true;
        assert!(on_key(&mut state, &esc, &mut tx));
        assert!(!state.model_menu_open, "then the model menu");
        assert!(state.cleanup_fine_open);

        assert!(on_key(&mut state, &esc, &mut tx));
        assert!(!state.cleanup_fine_open, "then the Fine-tune sheet");
        assert!(state.cleanup_open, "the dock is still up");
        assert!(
            state.cleanup_draft.noise_on,
            "closing a sheet keeps the draft"
        );

        assert!(on_key(&mut state, &esc, &mut tx));
        assert!(!state.cleanup_open, "last, the dock itself");
        assert!(
            !state.has_applied_cleanup(),
            "Esc reverts, nothing is applied"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dock_keys_flip_the_monitor_and_swallow_edit_shortcuts() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-keys");
        let mut tx = Tx::default();
        state.open_cleanup();
        assert_eq!(state.cleanup_preview_side, CleanupSide::Cleaned);

        assert!(on_key(&mut state, &dock_key("1"), &mut tx));
        assert_eq!(state.cleanup_preview_side, CleanupSide::Original);
        assert!(on_key(&mut state, &dock_key("2"), &mut tx));
        assert_eq!(state.cleanup_preview_side, CleanupSide::Cleaned);

        // Editing keys and `M` do nothing under the dock: no edit may land under a draft.
        state.selection = Some(Selection::new(0, 4_000, state.take_frames()));
        let frames = state.take_frames();
        for key in ["m", "b", "s", "x"] {
            assert!(
                on_key(&mut state, &dock_key(key), &mut tx),
                "{key} is swallowed"
            );
        }
        assert!(on_key(&mut state, &named_key(Key::Delete), &mut tx));
        assert_eq!(state.take_frames(), frames);
        assert!(state.markers().is_empty());
        assert!(!state.monitor_muted());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn enter_applies_one_pass_per_press_like_the_button() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-apply");
        let mut tx = Tx::default();
        state.open_cleanup();

        // Nothing is on, so Enter does nothing (CLN-10).
        assert!(on_key(&mut state, &named_key(Key::Enter), &mut tx));
        assert!(!state.cleanup_applying);

        state.set_cleanup_strength(0.6);
        assert!(on_key(&mut state, &named_key(Key::Enter), &mut tx));
        state.settle_render();
        assert_eq!(state.cleanup_pass_count(), 1, "A5: one pass appended");
        assert!(!state.cleanup_open, "apply closes the dock");

        // A second round appends a second pass, not a replacement.
        state.open_cleanup();
        state.set_cleanup_strength(0.8);
        assert!(on_key(&mut state, &named_key(Key::Enter), &mut tx));
        state.settle_render();
        assert_eq!(state.cleanup_pass_count(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_strength_macro_drives_the_draft_through_the_state() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-strength");
        state.open_cleanup();
        state.cleanup_draft.tone_on = true;
        state.cleanup_draft.tone_warmth_db = 2.0;

        state.set_cleanup_strength(1.0);
        assert_eq!(state.cleanup_draft.noise_db, CLEANUP_NOISE_MIN_DB);
        assert!(state.cleanup_draft.hum_on && state.cleanup_draft.deess_on);
        assert!(state.cleanup_draft.tone_on, "taste is untouched");
        assert_eq!(state.cleanup_draft.tone_warmth_db, 2.0);

        state.set_cleanup_strength(0.0);
        assert!(
            !state.cleanup_draft.to_settings().is_empty(),
            "tone is still on"
        );
        assert!(!state.cleanup_draft.noise_on);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dock_is_non_modal_timeline_still_scrubs() {
        let (mut state, path) = edit_state(vec![0.2; 16_000], 8_000, "dock-scrub");
        state.open_cleanup();
        assert!(state.cleanup_open);

        // C6: a click on the lane still seeks, and a drag still selects, with the dock up.
        state.begin_selection(4_000);
        state.finish_selection(true, 4_000, 0.0);
        assert_eq!(state.position_frames(), 4_000);
        state.begin_selection(2_000);
        state.drag_selection_to(6_000);
        state.finish_selection(false, 0, 0.0);
        assert!(state.selection.is_some());
        assert!(state.cleanup_open, "scrubbing does not close the dock");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn resize_keeps_draft_side_and_fine_tune() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-resize");
        state.open_cleanup();
        state.set_cleanup_strength(0.7);
        state.set_cleanup_preview_side(CleanupSide::Original);
        state.cleanup_fine_open = true;
        let draft = state.cleanup_draft;

        // R5: the layout is a pure function of the window, so walking through every size changes
        // nothing in the state.
        for (w, h) in [
            (1_024.0, 640.0),
            (1_024.0, 900.0),
            (1_280.0, 720.0),
            (1_440.0, 900.0),
            (1_024.0, 640.0),
        ] {
            let layout = DockLayout::for_window(w, h);
            let _ = (layout.rows, layout.height, layout.start_chips_wrap(6));
            assert_eq!(state.cleanup_draft, draft);
            assert_eq!(state.cleanup_preview_side, CleanupSide::Original);
            assert!(state.cleanup_fine_open && state.cleanup_open);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn applying_cleanup_is_one_undo_step_and_reopening_loads_it() {
        let (mut state, path) = edit_state(vec![0.2; 4_000], 8_000, "cleanup-apply");
        state.open_cleanup();
        assert!(state.cleanup_open);
        assert!(!state.cleanup_can_apply(), "nothing on cannot apply");

        state.cleanup_draft.noise_on = true;
        state.cleanup_draft.noise_db = -22.0;
        assert!(state.cleanup_can_apply());
        let proposed = state.cleanup_draft.to_settings();
        state.start_cleanup_apply(0.0);
        state.settle_render();

        assert!(!state.cleanup_open, "apply closes the sheet");
        assert!(state.has_applied_cleanup());
        assert_eq!(state.applied_cleanup(), proposed);
        assert_eq!(
            state.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("Cleanup applied")
        );

        state.open_cleanup();
        assert!(state.has_applied_cleanup());
        assert_eq!(state.cleanup_draft, CleanupDraft::from_settings(proposed));
        assert!(
            state.cleanup_can_apply(),
            "reopening may append another pass (D-24)"
        );

        assert!(state.undo_step());
        state.settle_render();
        assert!(!state.has_applied_cleanup(), "Undo removes the cleanup");
        state.open_cleanup();
        assert_eq!(state.cleanup_draft, CleanupDraft::default());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn removing_cleanup_is_undoable() {
        let (mut state, path) = edit_state(vec![0.2; 4_000], 8_000, "cleanup-remove");
        state.open_cleanup();
        state.cleanup_draft.deess_on = true;
        state.cleanup_draft.deess_amount = 55.0;
        let proposed = state.cleanup_draft.to_settings();
        state.start_cleanup_apply(0.0);
        state.settle_render();
        assert!(state.has_applied_cleanup());

        state.remove_cleanup(1.0);
        assert!(!state.has_applied_cleanup(), "remove deletes the operation");
        assert_eq!(
            state.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("Cleanup removed")
        );

        assert!(state.undo_step());
        state.settle_render();
        assert!(state.has_applied_cleanup(), "Undo restores the cleanup");
        assert_eq!(state.applied_cleanup(), proposed);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_sample_is_seven_seconds_from_the_selection_or_playhead() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 12], 8_000, "sample-window");
        state.selection = None;
        state.seek_frames(0);
        assert_eq!(
            state.cleanup_sample_window(),
            Some((0, 56_000)),
            "7 s from the playhead"
        );

        state.seek_frames(80_000);
        assert_eq!(
            state.cleanup_sample_window(),
            Some((40_000, 96_000)),
            "near the end the sample shifts back to keep 7 s"
        );

        state.selection = Some(Selection {
            start: 8_000,
            end: 16_000,
        });
        assert_eq!(
            state.cleanup_sample_window(),
            Some((8_000, 16_000)),
            "a short selection is used whole"
        );

        state.selection = Some(Selection {
            start: 8_000,
            end: 72_000,
        });
        assert_eq!(
            state.cleanup_sample_window(),
            Some((8_000, 64_000)),
            "a long selection uses its first 7 s"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_preview_caches_the_sample_and_both_audition_halves() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 2], 8_000, "audition-buffer");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.settle_render();

        let (buffer, half_frames) = state.cleanup_audition_buffer().expect("audition buffer");
        let window = state.cleanup_window.expect("sample window");
        assert_eq!(half_frames, window.1 - window.0, "one half is the sample");
        assert_eq!(
            buffer.frames(),
            half_frames * 3,
            "Original, Cleaned, then Removed"
        );
        assert_eq!(buffer.sample_rate, state.sample_rate);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_removed_segment_is_what_the_removing_passes_took_out() {
        // A2 in the app: Cleaned + Removed rebuilds Original for a removing-only draft.
        let samples: Vec<f32> = (0..8_000 * 2)
            .map(|i| (i as f32 * 0.07).sin() * 0.3 + (i as f32 * 1.9).sin() * 0.05)
            .collect();
        let (mut state, path) = edit_state(samples, 8_000, "removed-segment");
        state.open_cleanup();
        state.cleanup_draft.high_pass_on = true;
        state.cleanup_draft.high_pass_hz = 200.0;
        state.settle_render();

        let (buffer, half) = state.cleanup_audition_buffer().expect("audition buffer");
        let original = &buffer.samples[..half];
        let cleaned = &buffer.samples[half..half * 2];
        let removed = &buffer.samples[half * 2..];
        assert!(
            removed.iter().any(|s| s.abs() > 1e-3),
            "the high-pass removed something"
        );
        for i in 0..half {
            assert!(
                (cleaned[i] + removed[i] - original[i]).abs() < 1e-5,
                "frame {i}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn peek_flips_and_returns_to_previous_side() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-peek");
        let mut tx = Tx::default();
        state.open_cleanup();
        state.set_cleanup_preview_side(CleanupSide::Removed);

        assert!(on_key(&mut state, &dock_key("\\"), &mut tx));
        assert_eq!(state.cleanup_preview_side, CleanupSide::Original);
        assert_eq!(state.cleanup_peek_from, Some(CleanupSide::Removed));

        assert!(on_key(&mut state, &dock_key("\\"), &mut tx));
        assert_eq!(
            state.cleanup_preview_side,
            CleanupSide::Removed,
            "back where it was"
        );
        assert_eq!(state.cleanup_peek_from, None);

        // Choosing a side by hand while peeking ends the peek.
        assert!(on_key(&mut state, &dock_key("\\"), &mut tx));
        assert!(on_key(&mut state, &dock_key("2"), &mut tx));
        assert_eq!(state.cleanup_preview_side, CleanupSide::Cleaned);
        assert_eq!(state.cleanup_peek_from, None, "no stale return target");

        // From Original there is nothing to flip to.
        state.set_cleanup_preview_side(CleanupSide::Original);
        assert!(on_key(&mut state, &dock_key("\\"), &mut tx));
        assert_eq!(state.cleanup_preview_side, CleanupSide::Original);
        assert_eq!(state.cleanup_peek_from, None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn peek_pill_shown_only_while_peeking() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-peek-pill");
        let mut tx = Tx::default();
        state.open_cleanup();
        assert!(
            state.cleanup_peek_from.is_none(),
            "no pill on a normal monitor"
        );
        on_key(&mut state, &dock_key("\\"), &mut tx);
        assert!(state.cleanup_peek_from.is_some(), "the lane draws the pill");
        on_key(&mut state, &dock_key("\\"), &mut tx);
        assert!(state.cleanup_peek_from.is_none());
        // Closing the dock never leaves a peek behind for the next one.
        on_key(&mut state, &dock_key("\\"), &mut tx);
        state.close_cleanup();
        state.open_cleanup();
        assert!(state.cleanup_peek_from.is_none());
        assert_eq!(state.cleanup_preview_side, CleanupSide::Cleaned);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn esc_leaves_peek_before_closing_dock() {
        let (mut state, path) = edit_state(vec![0.2; 8_000], 8_000, "dock-peek-esc");
        let mut tx = Tx::default();
        let esc = named_key(Key::Escape);
        state.open_cleanup();
        state.set_cleanup_preview_side(CleanupSide::Cleaned);
        on_key(&mut state, &dock_key("\\"), &mut tx);
        state.cleanup_fine_open = true;

        assert!(on_key(&mut state, &esc, &mut tx));
        assert_eq!(
            state.cleanup_preview_side,
            CleanupSide::Cleaned,
            "peek ends first"
        );
        assert!(state.cleanup_fine_open && state.cleanup_open);
        assert!(on_key(&mut state, &esc, &mut tx));
        assert!(!state.cleanup_fine_open && state.cleanup_open);
        assert!(on_key(&mut state, &esc, &mut tx));
        assert!(!state.cleanup_open);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_settings_change_supersedes_the_running_preview_and_the_newest_wins() {
        // CLN-13, S4: a drag never queues stale work. The running preview is cancelled and the
        // newest key is the one that lands in the cache.
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 2], 8_000, "preview-supersede");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.maybe_start_preview(0.0);
        let first = state.render_job.as_ref().expect("first preview job");
        assert!(matches!(first.kind, RenderKind::Preview { .. }));
        let first_shared = Arc::clone(&first.shared);

        state.cleanup_draft.noise_db = -26.0;
        state.maybe_start_preview(0.0);
        assert!(
            first_shared.cancel.load(Ordering::Relaxed),
            "the superseded job is told to stop"
        );
        state.settle_render();

        let settings = state.cleanup_draft.to_settings();
        let window = state.cleanup_window.expect("sample window");
        let newest = CleanupPreviewKey::new(settings, state.take_version, window);
        assert!(
            state.cached_preview_matches(newest),
            "the newest key landed"
        );
        assert!(state.render_job.is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_live_preview_equals_a_plain_cleanup_after_a_late_stage_change() {
        // A1/A3 through the UI path: the second render reuses the cached denoise stage, and
        // the audition's Cleaned half is still exactly what `cleanup_wav` produces.
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 2], 8_000, "preview-stage-cache");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.settle_render();

        state.cleanup_draft.tone_on = true;
        state.cleanup_draft.tone_warmth_db = 2.0;
        state.settle_render();

        let (buffer, half_frames) = state.cleanup_audition_buffer().expect("audition buffer");
        let window = state.cleanup_window.expect("sample window");
        let rendered = match &state.loaded {
            Ok(loaded) => Arc::clone(&loaded.rendered),
            Err(_) => panic!("take is loaded"),
        };
        let sample = slice_wav(&rendered, window);
        let expected = aura_doc::cleanup_wav(&sample, state.cleanup_draft.to_settings());
        assert_eq!(
            &buffer.samples[half_frames..half_frames * 2],
            expected.wav.samples.as_slice(),
            "the staged render equals cleanup_wav"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Latency probe for S1/S2 (Slice 11): the whole worker path for a changed draft on a 7 s mono
    /// 48 kHz sample, from `maybe_start_preview` to the cached result, excluding the 60 ms debounce
    /// and the 16 ms poll. Run with
    /// `cargo test -p aura-ui preview_latency_probe -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing probe, not a correctness test"]
    fn preview_latency_probe() {
        let frames = 48_000 * 9;
        let samples: Vec<f32> = (0..frames)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                (t * 220.0 * std::f32::consts::TAU).sin() * 0.3 * (1.0 - (t * 3.0).fract())
                    + (((i as u32).wrapping_mul(2_654_435_761) >> 12) as f32 / 1_048_576.0 - 0.5)
                        * 0.02
            })
            .collect();
        let (mut state, path) = edit_state(samples, 48_000, "preview-latency");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.cleanup_draft.high_pass_on = true;
        state.cleanup_draft.deess_on = true;
        state.cleanup_draft.leveler_on = true;
        state.cleanup_draft.loudness_on = true;
        state.settle_render();

        let mut late = Vec::new();
        let mut denoise = Vec::new();
        for i in 1..=40 {
            state.cleanup_draft.tone_on = true;
            state.cleanup_draft.tone_warmth_db = (i % 12) as f32 * 0.5 + 0.5;
            let start = Instant::now();
            state.settle_render();
            late.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        for i in 1..=40 {
            state.cleanup_draft.noise_db = -10.0 - (i % 14) as f32;
            let start = Instant::now();
            state.settle_render();
            denoise.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let quantile = |v: &mut Vec<f64>, q: f64| {
            v.sort_by(|a, b| a.total_cmp(b));
            v[((v.len() - 1) as f64 * q).round() as usize]
        };
        println!(
            "preview worker path (excl. 30 ms debounce + 16 ms poll), 40 changes each:\n  tone-change   p50 {:.0} ms  p95 {:.0} ms\n  denoise-change p50 {:.0} ms  p95 {:.0} ms",
            quantile(&mut late, 0.5),
            quantile(&mut late, 0.95),
            quantile(&mut denoise, 0.5),
            quantile(&mut denoise, 0.95)
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Latency probe for S6 and D3: the scan on a long take, and open-to-scan-result through the
    /// dock. Run with `cargo test -p aura-ui scan_latency_probe -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing probe, not a correctness test"]
    fn scan_latency_probe() {
        let rate = 48_000;
        let long = hissy_take(600, rate);
        let start = Instant::now();
        let findings = analyze(&long, rate);
        println!(
            "analyze(10 min @ 48 kHz): {:.0} ms ({} slices, {:.0} s read)",
            start.elapsed().as_secs_f64() * 1000.0,
            findings.slices,
            findings.scanned_secs
        );
        drop(long);

        let (mut state, path) = edit_state(hissy_take(120, rate), rate, "scan-latency");
        let start = Instant::now();
        state.open_cleanup();
        let opened = start.elapsed().as_secs_f64() * 1000.0;
        while state.cleanup_scan_running() {
            state.poll_cleanup_scan();
            std::thread::sleep(Duration::from_millis(1));
        }
        let scanned = start.elapsed().as_secs_f64() * 1000.0;
        state.settle_render();
        let cleaned = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "open_cleanup returns {opened:.0} ms | scan result {scanned:.0} ms | cleaned sample ready {cleaned:.0} ms (2 min take)"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn closing_the_sheet_stops_listening() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "preview-listen-reset");
        state.open_cleanup();
        state.cleanup_listen = true;
        state.close_cleanup();
        assert!(!state.cleanup_listen, "closing ends the listen request");
        assert!(state.cleanup_audition.is_none());

        let _ = std::fs::remove_file(&path);
    }

    /// Voice-like bursts over steady white noise: a hissy take for the Auto-detect scan.
    fn hissy_take(seconds: usize, rate: u32) -> Vec<f32> {
        let mut seed = 0x2545_f491_u32;
        (0..seconds * rate as usize)
            .map(|index| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 8) as f32 / (1 << 24) as f32 - 0.5;
                let time = index as f32 / rate as f32;
                let voiced = if time.fract() < 0.5 {
                    (std::f32::consts::TAU * 140.0 * time).sin() * 0.3
                } else {
                    0.0
                };
                voiced + noise * 0.04
            })
            .collect()
    }

    #[test]
    fn dock_runs_scan_on_open_and_cancels_on_close() {
        let (mut state, path) = edit_state(hissy_take(6, 16_000), 16_000, "scan-lifecycle");
        state.open_cleanup();
        assert!(
            state.cleanup_scan_running(),
            "opening starts the scan (CLN-17)"
        );
        assert_eq!(cleanup_dock_status(&state).0, "Scanning on this device…");
        state.settle_render();
        assert!(state.cleanup_findings().is_some(), "the scan finishes");

        state.open_cleanup();
        assert!(state.cleanup_scan_running(), "reopening scans afresh");
        state.close_cleanup();
        assert!(
            matches!(state.cleanup_scan, CleanupScan::Idle),
            "closing drops the scan"
        );
        assert!(!state.poll_cleanup_scan());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn suggested_draft_starts_cleaned_loop() {
        let (mut state, path) = edit_state(hissy_take(6, 16_000), 16_000, "scan-suggested");
        state.open_cleanup();
        state.settle_render();
        let findings = state.cleanup_findings().expect("scan done");
        assert!(findings.hiss > Severity::None, "the fixture is hissy");
        assert!(state.cleanup_draft.noise_on, "noise reduction is proposed");
        assert_eq!(state.cleanup_preview_side, CleanupSide::Cleaned);
        assert!(
            state.cleanup_listen,
            "the cleaned loop starts by itself (D-29)"
        );
        assert_eq!(state.cleanup_start_selected(), Some(StartFrom::Suggested));
        assert!(
            !state.cleanup_draft.tone_on,
            "the scan never proposes tone (CLN-17)"
        );
        assert_eq!(
            state.export_loudness, None,
            "opening the dock does not move Export's target"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clean_take_says_nothing_to_fix() {
        let (mut state, path) = edit_state(vec![0.0; 16_000], 16_000, "scan-clean");
        state.open_cleanup();
        state.settle_render();
        let findings = state.cleanup_findings().expect("scan done");
        assert!(findings.is_clean());
        assert_eq!(found_summary(findings), "Nothing to fix");
        assert_eq!(state.cleanup_preview_side, CleanupSide::Original);
        assert!(!state.cleanup_listen, "nothing to play");
        assert!(state.cleanup_draft.to_settings().is_empty());
        assert!(!state.cleanup_has_suggestion());
        assert!(
            start_options(state.cleanup_has_suggestion()).first() != Some(&StartFrom::Suggested)
        );
        assert!(cleanup_dock_status(&state).0.starts_with("Scanned "));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn start_from_falls_back_to_presets_when_scan_fails() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "scan-failed");
        state.open_cleanup();
        state.cleanup_scan = CleanupScan::Failed("no".to_owned());
        assert!(!state.cleanup_has_suggestion());
        state.start_cleanup_from(StartFrom::Suggested);
        assert!(
            state.cleanup_draft.to_settings().is_empty(),
            "without a scan Suggested does nothing"
        );
        let preset = CleanupPreset::ALL[0];
        state.start_cleanup_from(StartFrom::Preset(preset));
        assert_eq!(
            state.cleanup_start_selected(),
            Some(StartFrom::Preset(preset))
        );
        state.start_cleanup_from(StartFrom::Nothing);
        assert!(state.cleanup_draft.to_settings().is_empty());
        assert_eq!(state.cleanup_start_selected(), Some(StartFrom::Nothing));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_hand_edit_during_the_scan_wins_over_the_proposal() {
        let (mut state, path) = edit_state(hissy_take(6, 16_000), 16_000, "scan-edit-wins");
        state.open_cleanup();
        state.cleanup_draft.tone_on = true;
        state.cleanup_draft.tone_warmth_db = 2.0;
        let mine = state.cleanup_draft;
        state.settle_render();
        assert!(state.cleanup_findings().is_some());
        assert_eq!(state.cleanup_draft, mine, "the user's draft is kept");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pin_click_moves_sample_window_and_restarts_loop() {
        let (mut state, path) = edit_state(hissy_take(20, 8_000), 8_000, "scan-pin-jump");
        state.open_cleanup();
        state.settle_render();
        assert!(state.cleanup_findings().is_some());
        assert_eq!(
            state.cleanup_window,
            Some((0, 56_000)),
            "starts at the playhead"
        );
        assert!(
            state.cleanup_audition_buffer().is_some(),
            "the first sample is ready"
        );
        let draft = state.cleanup_draft;
        let side = state.cleanup_preview_side;

        state.jump_cleanup_to(15.0);
        assert_eq!(
            state.cleanup_window,
            Some((92_000, 148_000)),
            "7 s centred on the pin"
        );
        assert_eq!(state.cleanup_draft, draft, "the draft is kept");
        assert_eq!(state.cleanup_preview_side, side, "the monitor is kept");
        assert!(
            state.cleanup_audition_buffer().is_none(),
            "the old render no longer matches"
        );
        state.settle_render();
        assert!(
            state.cleanup_audition_buffer().is_some(),
            "the new sample renders, and the loop restarts on it"
        );
        assert!(state.cleanup_listen, "the listen request survives the jump");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pin_list_is_the_innermost_layer_and_closes_with_the_dock() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "scan-pin-esc");
        state.open_cleanup();
        let spots = vec![
            aura_dsp::Spot {
                secs: 0.2,
                kind: FindingKind::Hiss,
                severity: Severity::Mild,
            },
            aura_dsp::Spot {
                secs: 0.3,
                kind: FindingKind::Rumble,
                severity: Severity::Mild,
            },
        ];
        state.cleanup_pin_menu = Some((0, spots.clone()));
        state.cleanup_preset_menu = true;
        state.dismiss_cleanup_layer();
        assert!(state.cleanup_pin_menu.is_none(), "the pin list goes first");
        assert!(state.cleanup_preset_menu && state.cleanup_open);

        state.cleanup_pin_menu = Some((0, spots));
        state.jump_cleanup_to(0.5);
        assert!(
            state.cleanup_pin_menu.is_none(),
            "choosing a spot closes the list"
        );
        state.cleanup_pin_menu = Some((1, Vec::new()));
        state.close_cleanup();
        assert!(state.cleanup_pin_menu.is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn found_row_toggle_flips_its_pass() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "scan-found-toggle");
        state.open_cleanup();
        for kind in [
            FindingKind::Hiss,
            FindingKind::Hum,
            FindingKind::Rumble,
            FindingKind::Sibilance,
            FindingKind::Levels,
            FindingKind::Loudness,
        ] {
            let pass = found_pass(kind);
            let before = state.cleanup_draft.pass_on(pass);
            state.toggle_cleanup_found(kind);
            assert_eq!(state.cleanup_draft.pass_on(pass), !before, "{kind:?} on");
            state.toggle_cleanup_found(kind);
            assert_eq!(state.cleanup_draft.pass_on(pass), before, "{kind:?} off");
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn removing_the_last_pass_keeps_the_earlier_one() {
        let (mut state, path) = edit_state(vec![0.2; 4_000], 8_000, "cleanup-remove-last");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.start_cleanup_apply(0.0);
        state.settle_render();
        let first = state.applied_cleanup();

        state.open_cleanup();
        state.cleanup_draft.noise_db = -24.0;
        state.start_cleanup_apply(1.0);
        state.settle_render();
        let second = state.applied_cleanup();
        assert_eq!(state.cleanup_pass_count(), 2);

        state.remove_cleanup(2.0);
        assert_eq!(state.cleanup_pass_count(), 1, "only the last pass goes");
        assert_eq!(state.applied_cleanup(), first, "the first pass stays");
        assert_eq!(
            state.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("Last cleanup removed")
        );

        assert!(state.undo_step());
        state.settle_render();
        assert_eq!(state.cleanup_pass_count(), 2, "Undo restores the pass");
        assert_eq!(state.applied_cleanup(), second);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_preview_cache_is_rebuilt_after_a_take_change_and_after_undo() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "preview-cache");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        state.settle_render();
        let first = state.cleanup_preview_peaks().expect("cleaned peaks");
        assert_eq!(
            state
                .cleanup_preview
                .borrow()
                .as_ref()
                .expect("cache")
                .key
                .take_version,
            state.take_version
        );

        let total = state.take_frames();
        state.commit(
            vec![Edit::Silence {
                range: Range::new(0, total),
            }],
            KEEP_VIEW,
        );
        state.settle_render();
        let second = state.cleanup_preview_peaks().expect("rebuilt peaks");
        assert!(
            !Rc::ptr_eq(&first.1, &second.1),
            "a new take invalidates it"
        );
        assert_eq!(
            state
                .cleanup_preview
                .borrow()
                .as_ref()
                .expect("cache")
                .key
                .take_version,
            state.take_version
        );

        assert!(state.undo_step());
        state.settle_render();
        let third = state.cleanup_preview_peaks().expect("peaks after undo");
        assert!(!Rc::ptr_eq(&second.1, &third.1), "undo invalidates it too");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn applying_the_same_settings_again_stacks_a_second_pass() {
        let (mut state, path) = edit_state(vec![0.2; 4_000], 8_000, "cleanup-stack");
        state.open_cleanup();
        state.cleanup_draft.hum_on = true;
        let proposed = state.cleanup_draft.to_settings();
        state.start_cleanup_apply(0.0);
        state.settle_render();
        assert_eq!(state.cleanup_pass_count(), 1);

        state.open_cleanup();
        assert!(
            state.cleanup_can_apply(),
            "a second pass may repeat the settings (D-24)"
        );
        assert_eq!(
            state.cleanup_draft,
            CleanupDraft::from_settings(proposed),
            "reopening loads the last pass"
        );
        state.toast = None;
        state.start_cleanup_apply(1.0);
        state.settle_render();

        assert!(!state.cleanup_open, "the second apply closes the sheet");
        assert_eq!(state.cleanup_pass_count(), 2, "the second pass stacks");
        assert_eq!(state.applied_cleanup(), proposed);
        assert_eq!(
            state.toast.as_ref().map(|toast| toast.message.as_str()),
            Some("Cleanup applied")
        );

        let _ = std::fs::remove_file(&path);
    }

    // --- D-18: long renders on workers -----------------------------------------------------

    #[test]
    fn poll_stays_fast_while_a_long_render_runs() {
        // A 90 s 48 kHz take with seeded noise, committed whole, so the re-render is real work.
        let samples: Vec<f32> = (0..48_000usize * 90)
            .map(|index| {
                let tone = (index as f32 * 0.013).sin() * 0.3;
                let noise =
                    ((index.wrapping_mul(2_654_435_761) % 1000) as f32 / 1000.0 - 0.5) * 0.04;
                tone + noise
            })
            .collect();
        let (path, _wav) = write_test_take(samples, 48_000, "poll-fast");
        let mut state = State::open(&path, true);
        let before = state.take_version;

        state
            .apply_action(EditAction::Normalize)
            .expect("normalize commits");
        assert_eq!(
            state.processing_label(),
            Some("Processing…"),
            "a refresh job is pending"
        );

        let mut tx = Tx::default();
        let now = tx.clock();
        let start = Instant::now();
        let _ = poll(&mut state, now, &mut tx);
        let elapsed = start.elapsed();
        eprintln!("poll_stays_fast_while_a_long_render_runs: one poll took {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(50),
            "one poll must return fast while the render runs, took {elapsed:?}"
        );

        state.settle_render();
        assert_eq!(state.processing_label(), None, "the render settled");
        assert!(
            state.take_version > before,
            "the settled render bumped the take version"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cleanup_apply_can_be_cancelled_without_touching_the_project() {
        let (mut state, path) = edit_state(vec![0.2; 4_000], 8_000, "cancel-apply");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;

        let mut tx = Tx::default();
        state.request_cleanup_apply(&mut tx);
        assert!(state.cleanup_open, "the sheet stays open while applying");
        assert!(
            !state.has_applied_cleanup(),
            "Apply no longer mutates the project up front"
        );

        state.cancel_cleanup_apply();
        state.settle_render();
        assert!(
            !state.has_applied_cleanup(),
            "Cancel leaves the project untouched"
        );
        assert!(state.cleanup_open, "Cancel leaves the sheet open");

        let _ = std::fs::remove_file(&path);
    }

    /// A finished download whose worker stored `outcome`.
    fn finished_download(
        selection: BackendSelection,
        outcome: ModelDownloadOutcome,
    ) -> ModelDownloadRun {
        let shared = Arc::new(ModelDownloadShared::new());
        shared.set_progress(0.75);
        *shared
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
        shared.finished.store(true, Ordering::Release);
        ModelDownloadRun { shared, selection }
    }

    #[test]
    fn a_cancelled_model_download_installs_nothing_and_says_so() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "model-cancel");
        state.cleanup_backend = BackendSelection::DeepFilterExe;
        state.model_download = Some(finished_download(
            BackendSelection::DeepFilterExe,
            ModelDownloadOutcome::Cancelled,
        ));

        assert!(state.finish_model_download(), "the finished run is taken");
        assert!(state.model_download.is_none());
        assert_eq!(state.model_status, ModelDownloadStatus::Cancelled);
        assert_eq!(
            state.cleanup_backend,
            BackendSelection::DeepFilterExe,
            "a cancel leaves the picked backend as it was"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_failed_model_download_keeps_the_real_message() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "model-failed");
        let message = String::from("the model server could not be reached: no network");
        state.cleanup_backend = BackendSelection::DeepFilterExe;
        state.model_download = Some(finished_download(
            BackendSelection::DeepFilterExe,
            ModelDownloadOutcome::Failed(message.clone()),
        ));

        assert!(state.finish_model_download());
        assert_eq!(state.model_status, ModelDownloadStatus::Failed(message));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_download_that_finishes_after_a_switch_does_not_change_the_choice() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "model-switched");
        // The person picked the embedded model while the external one downloaded.
        state.cleanup_backend = BackendSelection::Embedded;
        state.model_download = Some(finished_download(
            BackendSelection::DeepFilterExe,
            ModelDownloadOutcome::Installed,
        ));

        assert!(state.finish_model_download());
        assert_eq!(
            state.cleanup_backend,
            BackendSelection::Embedded,
            "the switch wins over the download that finished later"
        );
        assert_eq!(
            state.model_status,
            ModelDownloadStatus::Idle,
            "the installed model is not reported as the active one"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_preview_is_rendered_on_a_worker() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "preview-worker");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        let settings = state.cleanup_draft.to_settings();

        let mut tx = Tx::default();
        let _ = poll(&mut state, 0.0, &mut tx);
        assert!(
            state.cleanup_preview_peaks().is_none(),
            "the preview is not rendered synchronously"
        );
        assert!(
            state.processing_label() == Some("Processing…") || state.render_job.is_some(),
            "the preview runs on a worker"
        );

        state.settle_render();
        let cached = state.cleanup_preview_peaks().expect("cached cleaned peaks");
        let window = state.cleanup_window.expect("sample window");
        let rendered = Arc::clone(&state.loaded.as_ref().expect("take").rendered);
        let original = slice_wav(&rendered, window);
        let expected_wav = aura_doc::cleanup_wav(&original, settings).wav;
        let expected = Peaks::build(
            mono_samples(&expected_wav).as_ref(),
            expected_wav.sample_rate,
        );
        assert_eq!(
            cached.1.frames(),
            expected.frames(),
            "the worker's peaks cover the sample, not the whole take"
        );
        assert_eq!(
            cached.1.columns(0, expected.frames(), 8),
            expected.columns(0, expected.frames(), 8),
            "the worker's sample peaks match a synchronous sample cleanup"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn apply_is_disabled_while_a_render_is_pending() {
        // A 90 s 48 kHz take, like the fast-poll test, so the refresh really is pending.
        let samples: Vec<f32> = (0..48_000usize * 90)
            .map(|index| (index as f32 * 0.013).sin() * 0.3)
            .collect();
        let (path, _wav) = write_test_take(samples, 48_000, "apply-gate");
        let mut state = State::open(&path, true);
        // A draft that differs from the (empty) applied settings, so the gate is what disables it.
        state.cleanup_draft.noise_on = true;
        // A usable export name, so `export_can_start`'s false is due to the pending render.
        state.export_name = TextEdit::new("take".to_owned());
        state.selection = None;

        state
            .apply_action(EditAction::Normalize)
            .expect("normalize commits");
        assert_eq!(
            state.processing_label(),
            Some("Processing…"),
            "an edit render is pending"
        );
        assert!(
            !state.cleanup_can_apply(),
            "Apply is disabled while another render is pending (CLN-10)"
        );
        assert!(
            !state.export_can_start(),
            "Export waits for the pending render so it never encodes stale audio"
        );

        state.settle_render();
        assert_eq!(state.processing_label(), None, "the render settled");
        assert!(
            state.export_can_start(),
            "Export may start after the render"
        );

        // A fresh sheet starts with the applied settings (nothing on), then Noise is enabled.
        state.open_cleanup();
        assert!(!state.cleanup_can_apply(), "nothing on cannot apply");
        state.cleanup_draft.noise_on = true;
        assert!(
            state.cleanup_can_apply(),
            "Apply is enabled once no render is pending"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn apply_is_allowed_while_a_preview_is_pending() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "apply-preview");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;

        // One poll starts the before/after preview on a worker; it stays pending until finalized.
        let mut tx = Tx::default();
        let _ = poll(&mut state, 0.0, &mut tx);
        assert!(
            matches!(
                state.render_job.as_ref().map(|job| &job.kind),
                Some(RenderKind::Preview { .. })
            ),
            "a preview render is pending"
        );
        assert_eq!(
            state.processing_label(),
            None,
            "previews show no toolbar label"
        );

        assert!(
            state.cleanup_can_apply(),
            "a disposable preview must not block Apply (starting Apply supersedes it)"
        );

        state.start_cleanup_apply(0.0);
        state.settle_render();
        assert!(
            state.has_applied_cleanup(),
            "the apply superseded the preview and committed"
        );
        assert!(!state.cleanup_open, "apply closes the sheet");
        let cleanup_edits = state
            .loaded
            .as_ref()
            .expect("take")
            .project
            .edits()
            .iter()
            .filter(|edit| matches!(edit, Edit::Cleanup { .. }))
            .count();
        assert_eq!(cleanup_edits, 1, "exactly one cleanup operation");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn preview_failure_is_latched_and_not_respawned() {
        let (mut state, path) = edit_state(vec![0.1; 4_000], 8_000, "preview-fail");
        state.open_cleanup();
        state.cleanup_draft.noise_on = true;
        let window = state.cleanup_window.expect("sample window");
        let key = CleanupPreviewKey::new(
            state.cleanup_draft.to_settings(),
            state.take_version,
            window,
        );

        // Inject a finished preview job that failed, exactly as the worker would leave it.
        let shared = Arc::new(RenderShared::new());
        *shared.outcome.lock().unwrap() = Some(Err("model failed".to_owned()));
        shared.finished.store(true, Ordering::Release);
        state.render_generation = 11;
        state.render_job = Some(RenderJob {
            generation: 11,
            shared,
            started: 0.0,
            kind: RenderKind::Preview { key },
        });

        let mut tx = Tx::default();
        let _ = poll(&mut state, 0.0, &mut tx);
        assert_eq!(state.preview_failed, Some(key), "the failure is latched");
        assert!(
            state.render_job.is_none(),
            "a failed preview is not respawned immediately"
        );
        assert!(
            state.preview_failed_for_current(),
            "the lane shows the failure instead of a silent retry loop"
        );

        // A later poll must not respawn the same failed preview (CLN-12, no churn).
        let _ = poll(&mut state, 0.1, &mut tx);
        assert!(
            state.render_job.is_none(),
            "no unbounded retry loop for a failed preview"
        );
        assert!(state.preview_failed_for_current());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn finalize_adopts_the_worker_render_without_rendering_again() {
        let (mut state, path) = edit_state(vec![0.3; 8_000], 8_000, "adopt-render");
        let before = state.take_version;
        state.selection = None;
        state
            .apply_action(EditAction::Normalize)
            .expect("normalize commits");

        // Capture the worker's actual `Arc<Wav>` before the normal finalize installs it, so the
        // assertions below can catch a second render inside `install_rendered`.
        let worker_render = {
            let job = state.render_job.as_ref().expect("a render is pending");
            let deadline = Instant::now() + Duration::from_secs(30);
            while !job.shared.is_finished() {
                assert!(
                    Instant::now() < deadline,
                    "the render worker did not finish"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let outcome = job.shared.outcome.lock().unwrap();
            let outcome = outcome
                .as_ref()
                .expect("the worker stored an outcome")
                .as_ref()
                .expect("the render succeeded");
            let RenderOutcome::Take(take) = outcome else {
                panic!("a refresh worker must return a take");
            };
            Arc::clone(&take.rendered)
        };

        state.settle_render();
        assert_eq!(state.processing_label(), None, "the render settled");
        assert!(state.take_version > before);

        let ptr = Arc::as_ptr(&worker_render);
        {
            let loaded = state.loaded.as_ref().expect("take");
            assert!(
                Arc::ptr_eq(&worker_render, &loaded.rendered),
                "Export keeps the worker's own render, not a re-render"
            );
            let Playback::Silent(player) = &loaded.playback else {
                panic!("a headless take stays on the silent player");
            };
            assert_eq!(
                player.preview().samples().as_ptr(),
                worker_render.samples.as_ptr(),
                "playback adopted the worker's `Arc<Wav>` instead of re-rendering"
            );
            assert_eq!(player.preview().frames(), worker_render.frames());
        }

        // A second settle finds nothing to install and leaves that render in place.
        state.settle_render();
        let loaded = state.loaded.as_ref().expect("take");
        assert_eq!(
            Arc::as_ptr(&loaded.rendered),
            ptr,
            "settling again did not swap the render"
        );

        let _ = std::fs::remove_file(&path);
    }

    // --- S11b: autosave and reopen (MOD-04) ------------------------------------------------

    /// Write a test take and return its path (no Edit screen yet).
    fn write_test_take(samples: Vec<f32>, rate: u32, label: &str) -> (PathBuf, Wav) {
        use aura_io::{WavFormat, write_wav};

        let path =
            std::env::temp_dir().join(format!("aura-ui-s11b-{label}-{}.wav", std::process::id()));
        let wav = Wav {
            sample_rate: rate,
            channels: 1,
            samples,
        };
        write_wav(&path, &wav, WavFormat::Pcm16).expect("write the test take");
        (path, wav)
    }

    #[test]
    fn opening_a_take_loads_its_adjacent_project() {
        let (path, wav) = write_test_take(vec![0.1; 8_000], 8_000, "adjacent");
        let target = path.with_extension("aura");
        let _ = std::fs::remove_file(&target);
        let mut project = Project::new(wav);
        project.push(Edit::FadeIn {
            range: Range::new(0, 500),
        });
        project
            .save(&target, &path)
            .expect("save the adjacent project");
        let before = std::fs::read(&target).expect("read the saved project");

        let state = State::open(&path, true);
        assert_eq!(
            state.project_edits_len(),
            1,
            "the adjacent project is authoritative, not an empty one"
        );
        drop(state);
        assert_eq!(
            std::fs::read(&target).expect("read back"),
            before,
            "opening a take must not rewrite the project"
        );
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_take_without_a_project_starts_fresh_and_autosaves_empty() {
        let (path, _) = write_test_take(vec![0.1; 8_000], 8_000, "fresh");
        let target = path.with_extension("aura");
        let _ = std::fs::remove_file(&target);

        let state = State::open(&path, true);
        assert_eq!(state.project_edits_len(), 0);
        assert!(
            matches!(state.autosave.status(), SaveState::Saving),
            "a fresh take is scheduled for its first autosave"
        );
        drop(state);
        let (loaded, _) = Project::load(&target).expect("the fresh take autosaved on drop");
        assert!(loaded.edits().is_empty());
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_corrupt_adjacent_project_is_not_overwritten() {
        let (path, _) = write_test_take(vec![0.1; 8_000], 8_000, "corrupt-adjacent");
        let target = path.with_extension("aura");
        let bytes = b"not a project";
        std::fs::write(&target, bytes).expect("write the corrupt project");

        let state = State::open(&path, true);
        assert!(
            state
                .notice()
                .is_some_and(|note| note.contains("Could not load")),
            "the real load error is shown inline"
        );
        assert_eq!(state.project_edits_len(), 0, "the WAV opens with no edits");
        drop(state);
        assert_eq!(
            std::fs::read(&target).expect("read back"),
            bytes,
            "a read failure must not be overwritten by an empty autosave"
        );
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dropping_during_an_in_flight_save_writes_the_latest_edit() {
        let (mut state, path) = edit_state(vec![0.1; 80_000], 8_000, "autosave-in-flight");
        let target = path.with_extension("aura");
        let _ = std::fs::remove_file(&target);

        state.commit(
            vec![Edit::FadeIn {
                range: Range::new(0, 100),
            }],
            KEEP_VIEW,
        );
        state.tick_autosave(0.0);
        state.tick_autosave(1.0);
        assert!(
            matches!(state.autosave.status(), SaveState::Saving),
            "the first save is running"
        );

        // A newer edit lands while the worker owns version 1.
        state.commit(
            vec![Edit::Silence {
                range: Range::new(200, 300),
            }],
            KEEP_VIEW,
        );
        drop(state);

        let (loaded, _) = Project::load(&target).expect("the flush joined and wrote last");
        assert_eq!(loaded.edits().len(), 2, "the last edit was not lost");
        assert!(
            matches!(loaded.edits().last(), Some(Edit::Silence { .. })),
            "the newest state, not the in-flight snapshot"
        );
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn autosave_writes_the_latest_edit_after_one_quiet_second() {
        let (mut state, path) = edit_state(vec![0.2; 800], 8_000, "autosave-e2e");
        let target = path.with_extension("aura");
        let _ = std::fs::remove_file(&target);

        // A burst of two edits inside the debounce window.
        state.selection = Some(Selection::new(0, 100, 800));
        state.commit(
            vec![Edit::FadeIn {
                range: Range::new(0, 100),
            }],
            KEEP_VIEW,
        );
        state.selection = Some(Selection::new(100, 200, 800));
        state.commit(
            vec![Edit::FadeOut {
                range: Range::new(100, 200),
            }],
            KEEP_VIEW,
        );
        let expected: Vec<Edit> = state
            .loaded
            .as_ref()
            .expect("take")
            .project
            .edits()
            .to_vec();

        state.tick_autosave(0.0);
        assert!(!target.exists(), "nothing is written inside the window");
        state.tick_autosave(0.5);
        assert!(!target.exists(), "still inside the one second window");
        state.tick_autosave(1.0);
        for _ in 0..200 {
            if target.exists() && matches!(state.autosave.status(), SaveState::Saved) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            state.tick_autosave(2.0);
        }

        assert!(target.exists(), "the autosave exists next to the take");
        assert_eq!(state.autosave.status(), &SaveState::Saved);
        let (loaded, source) = Project::load(&target).expect("the autosave loads");
        assert_eq!(loaded.edits(), expected.as_slice(), "the latest edit list");
        assert_eq!(loaded.edits().len(), 2, "the burst produced one file");
        assert_eq!(source, path);
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn dropping_the_editor_flushes_the_last_edit() {
        let (mut state, path) = edit_state(vec![0.1; 400], 8_000, "autosave-flush");
        let target = path.with_extension("aura");
        let _ = std::fs::remove_file(&target);
        state.commit(
            vec![Edit::FadeIn {
                range: Range::new(0, 100),
            }],
            KEEP_VIEW,
        );

        // No poll and no debounce tick: the drop is the only chance to write.
        drop(state);
        let (loaded, _) = Project::load(&target).expect("the pending save flushed on drop");
        assert_eq!(loaded.edits().len(), 1);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&path);
    }

    // --- S12a: the rest of the keyboard map (Ctrl+A, Home/End, nudge, I/O, M, ?) ------------

    #[test]
    fn select_all_covers_the_whole_take() {
        assert_eq!(select_all(0), None, "an empty take has nothing to select");
        assert_eq!(
            select_all(4_000),
            Some(Selection {
                start: 0,
                end: 4_000
            })
        );

        let (mut state, path) = edit_state(vec![0.2; 800], 8_000, "select-all");
        state.selection = Some(Selection::new(100, 200, 800));
        state.select_whole_take();
        assert_eq!(state.selection, Some(Selection { start: 0, end: 800 }));
        assert!(
            state.selection_readout().is_some(),
            "the toolbar readout appears"
        );

        // Through the real key: Rune sends Ctrl+A as `Key::Command('a')` on Windows.
        state.selection = None;
        let mut tx = Tx::default();
        let command = rune::Mods {
            ctrl: true,
            cmd: true,
            ..Default::default()
        };
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Command('a'),
                mods: command
            },
            &mut tx
        ));
        assert_eq!(state.selection, Some(Selection { start: 0, end: 800 }));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn home_and_end_move_the_playhead_and_clear_the_selection() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "home-end");
        let mut tx = Tx::default();

        state.selection = Some(Selection::new(100, 200, 800));
        state.seek_frames(120);
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Home,
                mods: Default::default()
            },
            &mut tx
        ));
        assert_eq!(state.position_frames(), 0, "Home is the start");
        assert!(state.selection.is_none(), "Home clears the selection");

        state.selection = Some(Selection::new(100, 200, 800));
        state.seek_frames(120);
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::End,
                mods: Default::default()
            },
            &mut tx
        ));
        assert_eq!(state.position_frames(), 800, "End is the last frame");
        assert!(state.selection.is_none(), "End clears the selection");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn nudge_steps_ten_ms_or_one_second_and_clamps_at_both_ends() {
        assert_eq!(nudge_step_frames(48_000, false), 480, "10 ms at 48 kHz");
        assert_eq!(nudge_step_frames(48_000, true), 48_000, "1 s at 48 kHz");
        assert_eq!(nudge_step_frames(44_100, false), 441, "rounded, never zero");
        assert_eq!(nudge_step_frames(0, false), 0, "no take, no step");

        assert_eq!(nudge_position(1_000, true, 480, 10_000), 1_480);
        assert_eq!(nudge_position(1_000, false, 480, 10_000), 520);
        assert_eq!(
            nudge_position(0, false, 480, 10_000),
            0,
            "clamped at the start"
        );
        assert_eq!(
            nudge_position(9_800, true, 480, 10_000),
            10_000,
            "clamped at the end"
        );
        assert_eq!(nudge_position(10_000, true, 480, 10_000), 10_000);

        let (mut state, path) = edit_state(vec![0.1; 48_000], 48_000, "nudge");
        let mut tx = Tx::default();
        let selection = Selection::new(4_000, 8_000, 48_000);
        state.selection = Some(selection);
        state.seek_frames(24_000);

        on_key(
            &mut state,
            &KeyEvent {
                key: Key::Right,
                mods: Default::default(),
            },
            &mut tx,
        );
        assert_eq!(state.position_frames(), 24_480, "→ is 10 ms");
        assert_eq!(
            state.selection,
            Some(selection),
            "nudging keeps the selection"
        );

        on_key(
            &mut state,
            &KeyEvent {
                key: Key::Left,
                mods: Default::default(),
            },
            &mut tx,
        );
        assert_eq!(state.position_frames(), 24_000);

        let shift = rune::Mods {
            shift: true,
            ..Default::default()
        };
        on_key(
            &mut state,
            &KeyEvent {
                key: Key::Right,
                mods: shift,
            },
            &mut tx,
        );
        assert_eq!(state.position_frames(), 48_000, "Shift+→ is 1 s, clamped");

        on_key(
            &mut state,
            &KeyEvent {
                key: Key::Left,
                mods: Default::default(),
            },
            &mut tx,
        );
        assert_eq!(state.position_frames(), 47_520);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn selection_in_and_out_keep_the_other_edge() {
        // Only one edge set is an empty range, so the next key can complete it.
        let only_in = selection_with_in(None, 100, 1_000);
        assert_eq!(
            only_in,
            Selection {
                start: 100,
                end: 100
            }
        );
        assert!(only_in.is_empty());

        // In then out.
        let both = selection_with_out(Some(only_in), 300, 1_000);
        assert_eq!(
            both,
            Selection {
                start: 100,
                end: 300
            }
        );

        // Out then in.
        let only_out = selection_with_out(None, 300, 1_000);
        assert!(only_out.is_empty());
        assert_eq!(
            selection_with_in(Some(only_out), 100, 1_000),
            Selection {
                start: 100,
                end: 300
            }
        );

        // Each key sets its own edge and keeps the other when it is on the right side.
        let existing = Selection {
            start: 100,
            end: 400,
        };
        assert_eq!(
            selection_with_in(Some(existing), 200, 1_000),
            Selection {
                start: 200,
                end: 400
            }
        );
        assert_eq!(
            selection_with_out(Some(existing), 300, 1_000),
            Selection {
                start: 100,
                end: 300
            }
        );

        // An inverted pair collapses to an empty range at the playhead, never a panic.
        assert_eq!(
            selection_with_in(Some(existing), 500, 1_000),
            Selection {
                start: 500,
                end: 500
            }
        );
        assert_eq!(
            selection_with_out(Some(existing), 50, 1_000),
            Selection { start: 50, end: 50 }
        );

        // Clamped to the take.
        assert_eq!(
            selection_with_out(None, 5_000, 1_000),
            Selection {
                start: 1_000,
                end: 1_000
            }
        );
    }

    #[test]
    fn i_and_o_build_a_selection_at_the_playhead() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "in-out");
        let mut tx = Tx::default();
        let i = KeyEvent {
            key: Key::Text("i".into()),
            mods: Default::default(),
        };
        let o = KeyEvent {
            key: Key::Text("o".into()),
            mods: Default::default(),
        };

        state.seek_frames(1_000);
        assert!(on_key(&mut state, &i, &mut tx));
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_000,
                end: 1_000
            })
        );
        assert!(
            state.selection_readout().is_none(),
            "one edge is not a readout yet"
        );

        state.seek_frames(3_000);
        assert!(on_key(&mut state, &o, &mut tx));
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_000,
                end: 3_000
            })
        );
        assert!(
            state.selection_readout().is_some(),
            "both edges show the readout"
        );

        // O before I builds the same range.
        state.selection = None;
        state.seek_frames(3_000);
        on_key(&mut state, &o, &mut tx);
        state.seek_frames(1_000);
        on_key(&mut state, &i, &mut tx);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_000,
                end: 3_000
            })
        );

        // An inverted pair collapses instead of panicking: the playhead lands after the out.
        state.seek_frames(4_000);
        on_key(&mut state, &i, &mut tx);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 4_000,
                end: 4_000
            })
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn m_toggles_the_monitor_without_an_edit() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "mute");
        let mut tx = Tx::default();
        let rendered = rendered_samples(&state);
        let edits = state.project_edits_len();
        let m = KeyEvent {
            key: Key::Text("m".into()),
            mods: Default::default(),
        };

        assert!(!state.monitor_muted(), "the monitor starts on");
        assert!(on_key(&mut state, &m, &mut tx));
        assert!(state.monitor_muted(), "M mutes the monitor");
        assert_eq!(
            state.project_edits_len(),
            edits,
            "mute is not an undoable edit"
        );
        assert_eq!(
            rendered_samples(&state),
            rendered,
            "mute never touches the rendered take or export"
        );
        on_key(&mut state, &m, &mut tx);
        assert!(!state.monitor_muted(), "M unmutes again");
        let _ = std::fs::remove_file(&path);
    }

    /// A fake output stream for the monitor wiring: records the gain it was last given.
    #[derive(Default)]
    struct RecordingMonitor {
        muted: std::cell::Cell<Option<bool>>,
    }

    impl MonitorSink for RecordingMonitor {
        fn set_monitor_muted(&self, muted: bool) {
            self.muted.set(Some(muted));
        }
    }

    #[test]
    fn monitor_mute_survives_a_device_reopen_after_an_error() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "mute-reopen");
        state.toggle_monitor();
        assert!(state.monitor_muted(), "M mutes the monitor");

        // The failed-open arm keeps the silent player and only records the error. The mute lives
        // on the screen, not on the stream, so the error cannot clear it.
        if let Ok(loaded) = &mut state.loaded {
            loaded.device_error = Some("no output device".to_owned());
        }
        assert!(state.monitor_muted(), "a failed open keeps the mute");

        // The next successful open applies the screen's mute to the fresh stream.
        let reopened = RecordingMonitor::default();
        attach_monitor(state.monitor_muted(), &reopened);
        assert_eq!(
            reopened.muted.get(),
            Some(true),
            "a stream reopened after an error starts muted"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_new_take_starts_with_the_monitor_audible() {
        let (mut previous, previous_path) = edit_state(vec![0.1; 800], 8_000, "mute-old-take");
        previous.toggle_monitor();
        assert!(previous.monitor_muted());

        // Opening another take builds a fresh screen; the mute must not follow it.
        let (next, next_path) = edit_state(vec![0.1; 800], 8_000, "mute-new-take");
        assert!(!next.monitor_muted(), "a new take resets the monitor mute");
        let _ = std::fs::remove_file(&previous_path);
        let _ = std::fs::remove_file(&next_path);
    }

    #[test]
    fn question_mark_opens_the_sheet_and_escape_closes_it_first() {
        let (mut state, path) = edit_state(vec![0.1; 800], 8_000, "shortcuts-key");
        let mut tx = Tx::default();
        let selection = Selection::new(100, 700, 800);
        state.selection = Some(selection);

        let question = KeyEvent {
            key: Key::Text("?".into()),
            mods: rune::Mods {
                shift: true,
                ..Default::default()
            },
        };
        assert!(on_key(&mut state, &question, &mut tx));
        assert!(state.shortcuts_shown(), "? opens the keyboard map");

        // Nothing fires while the sheet is up: T would trim, ? must not toggle it closed.
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("t".into()),
                mods: Default::default()
            },
            &mut tx
        ));
        assert_eq!(
            state.project_edits_len(),
            0,
            "T is ignored behind the sheet"
        );
        assert!(state.shortcuts_shown());
        on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("?".into()),
                mods: Default::default(),
            },
            &mut tx,
        );
        assert!(state.shortcuts_shown(), "? does not close the sheet");

        // The first Esc closes the sheet and leaves the selection alone.
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Escape,
                mods: Default::default()
            },
            &mut tx
        ));
        assert!(!state.shortcuts_shown(), "Esc closes the sheet first");
        assert_eq!(state.selection, Some(selection), "the selection survives");

        // The next Esc is the canvas's clear-selection.
        on_key(
            &mut state,
            &KeyEvent {
                key: Key::Escape,
                mods: Default::default(),
            },
            &mut tx,
        );
        assert!(state.selection.is_none(), "then Esc clears the selection");

        // The sheet's own open/close pair is the same state machine the X uses.
        state.open_shortcuts();
        assert!(state.shortcuts_shown());
        state.close_shortcuts();
        assert!(!state.shortcuts_shown());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn l_toggles_loop_and_shift_space_starts_one_second_preroll() {
        let (mut state, path) = edit_state(vec![0.1; 32_000], 8_000, "loop-preroll");
        let mut tx = Tx::default();
        let selection = Selection::new(12_000, 20_000, 32_000);
        state.selection = Some(selection);

        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("l".into()),
                mods: Default::default()
            },
            &mut tx
        ));
        assert!(state.loop_enabled, "L turns the loop on");
        {
            let Ok(loaded) = &state.loaded else {
                panic!("the take loads")
            };
            let Playback::Silent(player) = &loaded.playback else {
                panic!("a headless screen plays silently")
            };
            assert_eq!(
                player.transport().loop_range(),
                Some((selection.start, selection.end)),
                "the selection becomes the loop range"
            );
        }

        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("L".into()),
                mods: Default::default()
            },
            &mut tx
        ));
        assert!(!state.loop_enabled, "L again turns the loop off");
        {
            let Ok(loaded) = &state.loaded else {
                panic!("the take loads")
            };
            let Playback::Silent(player) = &loaded.playback else {
                panic!("a headless screen plays silently")
            };
            assert_eq!(
                player.transport().loop_range(),
                None,
                "turning the loop off clears the range"
            );
        }

        // The pre-roll starts one second (8 000 frames at 8 kHz) before the in point.
        state.seek_frames(28_000);
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text(" ".into()),
                mods: rune::Mods {
                    shift: true,
                    ..Default::default()
                }
            },
            &mut tx
        ));
        assert_eq!(
            state.position_frames(),
            selection.start - 8_000,
            "Shift+Space rewinds 1 s ahead of the selection in point"
        );
        assert!(state.is_playing(), "Shift+Space starts playback");

        // With no selection the playhead is the anchor, and it never goes below zero.
        state.selection = None;
        state.seek_frames(500);
        state.play_preroll();
        assert_eq!(
            state.position_frames(),
            0,
            "the pre-roll saturates at the start"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn loop_stays_inside_the_selection_after_playback_starts() {
        let (mut state, path) = edit_state(vec![0.2; 8_000 * 4], 8_000, "loop-wrap");
        let selection = Selection::new(8_000, 16_000, 32_000);
        state.selection = Some(selection);
        state.toggle_loop();
        assert!(state.loop_enabled, "the loop is on");
        state.seek_frames(8_000);
        state.start_playback();
        assert!(state.is_playing(), "playback starts at the in point");

        // 5 s at 8 kHz is 40 000 frames: five whole loop periods on a 4 s take, so the pull
        // must wrap instead of running to the take's end.
        state.advance(5.0);
        let position = state.position_frames();
        assert!(
            (selection.start..=selection.end).contains(&position),
            "the loop holds the playhead in the selection: {position}"
        );
        assert!(state.is_playing(), "looping never pauses at the out point");

        state.advance(5.0);
        let position = state.position_frames();
        assert!(
            (selection.start..=selection.end).contains(&position),
            "a second span of playback stays in the selection: {position}"
        );
        assert!(state.is_playing());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clearing_the_selection_turns_the_loop_off_and_stops_at_the_end_guard() {
        let (mut state, path) = edit_state(vec![0.2; 8_000 * 4], 8_000, "loop-clear");
        let selection = Selection::new(8_000, 16_000, 32_000);
        state.selection = Some(selection);
        state.toggle_loop();
        assert!(state.loop_enabled, "the loop is on with a selection");

        // Esc / Home / End drop the selection; the lit button must not survive without a
        // range, or the run would play straight past the out point.
        state.clear_selection();
        assert!(!state.loop_enabled, "no selection means no loop");
        {
            let Ok(loaded) = &state.loaded else {
                panic!("the take loads")
            };
            let Playback::Silent(player) = &loaded.playback else {
                panic!("a headless screen plays silently")
            };
            assert_eq!(
                player.transport().loop_range(),
                None,
                "the transport's loop range is cleared"
            );
        }

        // With the loop off the end guard is live again: a run past a selection stops on
        // its out point instead of playing on.
        state.selection = Some(selection);
        state.seek_frames(12_000);
        state.start_playback();
        state.advance(2.0);
        assert!(!state.is_playing(), "the run stops at the out point");
        assert_eq!(state.position_frames(), 16_000, "the playhead rests on it");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn speed_selector_sets_playback_rate_without_editing_project() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "speed");
        let edit_version = state.edit_version;
        let edits = state.project_edits_len();
        let duration = state.duration_secs;
        let take_frames = state.take_frames();

        assert_eq!(state.playback_rate, 1.0, "playback starts at real time");
        state.set_playback_rate(PLAYBACK_RATES[2]);
        assert_eq!(state.playback_rate, 1.5);
        assert_eq!(
            state.edit_version, edit_version,
            "speed never bumps a version"
        );
        assert_eq!(
            state.project_edits_len(),
            edits,
            "speed never edits the take"
        );
        assert_eq!(
            state.duration_secs, duration,
            "the take's duration is untouched"
        );
        assert_eq!(state.take_frames(), take_frames);
        {
            let Ok(loaded) = &state.loaded else {
                panic!("the take loads")
            };
            assert!(
                loaded.project.edits().is_empty(),
                "the project's edit list stays empty"
            );
        }

        state.set_playback_rate(9.0);
        assert_eq!(state.playback_rate, 2.0, "the speed clamps to 2×");
        state.set_playback_rate(f32::NAN);
        assert_eq!(state.playback_rate, 1.0, "a non-finite speed is real time");
        assert_eq!(state.edit_version, edit_version, "still no version bump");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_shortcut_sheet_lists_every_group_from_the_map() {
        let titles: Vec<&str> = SHORTCUT_GROUPS.iter().map(|group| group.title).collect();
        assert_eq!(titles, ["Record", "Edit", "Selection", "Transport"]);

        let keys: Vec<&str> = SHORTCUT_GROUPS
            .iter()
            .flat_map(|group| group.rows.iter().map(|(keys, _)| *keys))
            .collect();
        for chord in ["Ctrl+A", "Home / End", "← / →", "I / O", "M", "?"] {
            assert!(keys.contains(&chord), "the sheet lists {chord}");
        }
        assert!(
            SHORTCUT_GROUPS.iter().all(|group| !group.rows.is_empty()),
            "no empty group"
        );
    }

    #[test]
    fn a_corrupt_project_is_an_error_not_a_panic() {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-corrupt-project-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the project folder");
        let path = dir.join("take-0001.aura");
        std::fs::write(&path, b"not a project").expect("write the corrupt file");

        let error = State::open_project(&path, true)
            .err()
            .expect("the corrupt project must fail");
        assert!(error.contains("JSON"), "real message: {error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_toolbar_at_1440_is_the_five_verbs_readout_spacer_cleanup_and_export() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 30], 8_000, "toolbar-1440");
        state.set_scene_selection();

        assert_eq!(
            toolbar_items(&state),
            vec![
                ToolbarItem::Trim,
                ToolbarItem::Fade,
                ToolbarItem::Normalize,
                ToolbarItem::Delete,
                ToolbarItem::Silence,
                ToolbarItem::Marker,
                ToolbarItem::Divider,
                ToolbarItem::Readout,
                ToolbarItem::Spacer,
                ToolbarItem::Zoom,
                ToolbarItem::Cleanup,
                ToolbarItem::Primary,
            ],
            "the bar carries the edit verbs, Marker, the readout and both take-level actions"
        );

        // Without a selection the readout is absent and everything else stays put.
        state.selection = None;
        assert_eq!(
            toolbar_items(&state),
            vec![
                ToolbarItem::Trim,
                ToolbarItem::Fade,
                ToolbarItem::Normalize,
                ToolbarItem::Delete,
                ToolbarItem::Silence,
                ToolbarItem::Marker,
                ToolbarItem::Divider,
                ToolbarItem::Spacer,
                ToolbarItem::Zoom,
                ToolbarItem::Cleanup,
                ToolbarItem::Primary,
            ]
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_toolbar_readout_switches_form_at_the_compact_threshold() {
        let bounds = Some((8.4, 24.6));

        for width in [1_440.0, 1_439.0] {
            let readout = toolbar_readout(width, bounds, 100.0).expect("a selection has a readout");
            assert_eq!(readout.form, ReadoutForm::Full, "{width} pt is wide");
            assert_eq!(readout.text, "Sel 0:08.4 – 0:24.6 (16.2 s)");
            assert_eq!(readout.max_width, 360.0, "{width} pt keeps the cap");
        }

        for width in [1_400.0, 1_399.0, 1_180.0, 1_024.0] {
            let readout = toolbar_readout(width, bounds, 100.0).expect("a selection has a readout");
            assert_eq!(readout.form, ReadoutForm::Compact, "{width} pt is narrow");
            assert_eq!(readout.text, "Sel 0:08.4–0:24.6 (16.2 s)");
            assert_eq!(readout.max_width, 360.0, "{width} pt keeps the 360 pt cap");
        }

        assert!(
            toolbar_readout(1_440.0, None, 100.0).is_none(),
            "no selection is no readout"
        );
    }

    #[test]
    fn every_width_from_1024_to_1920_keeps_the_verbs_and_take_actions() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 30], 8_000, "toolbar-widths");
        state.set_scene_selection();
        let bounds = state.selection_bounds();
        assert!(bounds.is_some());

        for width in 1_024..=1_920 {
            let width = width as f32;
            let items = toolbar_items(&state);
            for verb in [
                ToolbarItem::Trim,
                ToolbarItem::Fade,
                ToolbarItem::Normalize,
                ToolbarItem::Delete,
                ToolbarItem::Silence,
                ToolbarItem::Divider,
                ToolbarItem::Readout,
                ToolbarItem::Spacer,
                ToolbarItem::Zoom,
                ToolbarItem::Cleanup,
                ToolbarItem::Primary,
            ] {
                assert!(
                    items.contains(&verb),
                    "{width} pt drops {verb:?} from the bar"
                );
            }
            let readout = toolbar_readout(width, bounds, state.zoom_percent)
                .unwrap_or_else(|| panic!("{width} pt has a readout for its selection"));
            assert_eq!(readout.max_width, 360.0);
            assert!(!readout.text.is_empty());
        }

        // Without a selection the readout is the only item that goes away at any width.
        state.selection = None;
        for width in [1_024.0, 1_180.0, 1_440.0, 1_920.0] {
            let items = toolbar_items(&state);
            assert!(!items.contains(&ToolbarItem::Readout));
            for verb in [
                ToolbarItem::Trim,
                ToolbarItem::Fade,
                ToolbarItem::Normalize,
                ToolbarItem::Delete,
                ToolbarItem::Silence,
                ToolbarItem::Cleanup,
                ToolbarItem::Primary,
            ] {
                assert!(items.contains(&verb), "{width} pt keeps {verb:?}");
            }
            assert!(toolbar_readout(width, None, 100.0).is_none());
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_overflow_opens_a_recording_then_carries_history_export_and_record() {
        assert_eq!(
            overflow_items(),
            [
                OverflowItem::Open,
                OverflowItem::Undo,
                OverflowItem::Redo,
                OverflowItem::Export,
                OverflowItem::Record,
            ],
            "zoom moved to the transport bar"
        );
    }

    #[test]
    fn narrow_windows_get_icon_only_chrome() {
        assert!(compact_chrome(1_024.0));
        assert!(compact_chrome(COMPACT_CHROME_AT));
        assert!(!compact_chrome(COMPACT_CHROME_AT + 1.0));
        assert!(!compact_chrome(1_920.0));
    }

    #[test]
    fn the_fade_menu_opens_both_actions_and_they_map_to_the_right_edits() {
        let (mut state, path) = edit_state(vec![0.5; 8_000], 8_000, "fade-menu");
        assert_eq!(
            FADE_MENU,
            [
                (Glyph::FadeIn, "Fade in", "fade-in", EditAction::FadeIn),
                (Glyph::FadeOut, "Fade out", "fade-out", EditAction::FadeOut),
            ],
            "the menu lists both fade actions with their own glyphs"
        );

        state
            .apply_action(EditAction::FadeIn)
            .expect("Fade in runs");
        let samples = rendered_samples(&state);
        assert!(
            samples[0].abs() < 0.05,
            "fade in starts near silence, got {}",
            samples[0]
        );
        assert!(
            (samples[samples.len() - 1] - 0.5).abs() < 0.01,
            "fade in ends at full level"
        );

        assert!(state.undo_step());
        state
            .apply_action(EditAction::FadeOut)
            .expect("Fade out runs");
        let samples = rendered_samples(&state);
        assert!(
            (samples[0] - 0.5).abs() < 0.01,
            "fade out starts at full level"
        );
        assert!(
            samples[samples.len() - 1].abs() < 0.05,
            "fade out ends near silence"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_take_title_uses_sentence_case_with_the_project_extension() {
        assert_eq!(take_title("take-0001.wav"), "Take 0001.aura");
        assert_eq!(
            take_title("podcast-intro—take-01.wav"),
            "Podcast intro — Take 01.aura"
        );
        assert_eq!(
            take_title("Podcast intro — Take 02.aura"),
            "Podcast intro — Take 02.aura"
        );
        assert_eq!(take_title("MY-GREAT-TAKE.wav"), "My great take.aura");
        // An imported file keeps its own name, so its audio extension is stripped too.
        assert_eq!(take_title("voice memo.flac"), "Voice memo.aura");
        assert_eq!(take_title("MIX.MP3"), "Mix.aura");
    }

    #[test]
    fn selection_release_snaps_edges_to_zero_crossings_and_arms_indicator() {
        // 8 kHz mono: zero crossings at frames 1_000 and 2_000 (radius = 40 frames at 5 ms).
        let mut samples = vec![0.4_f32; 4_000];
        for s in &mut samples[1_000..2_000] {
            *s = -0.4;
        }
        let (mut state, path) = edit_state(samples, 8_000, "zero-cross-snap");
        state.begin_selection(1_012);
        state.drag_selection_to(1_988);
        let snapped = state.finish_selection(false, 0, 5.0);
        assert!(snapped, "both edges snap to the nearby zero crossings");
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_000,
                end: 2_000,
            })
        );
        assert_eq!(state.snap_indicator_until, Some(6.0));

        let mut tx = Tx::default();
        poll(&mut state, 5.5, &mut tx);
        assert!(
            state.snap_indicator_until.is_some(),
            "still visible before 1 s"
        );
        poll(&mut state, 6.0, &mut tx);
        assert!(state.snap_indicator_until.is_none(), "clears at 1 s");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn edge_drag_resizes_selection_and_snaps_to_zero_crossing() {
        // 8 kHz mono: zero crossings at frames 1_000 and 2_000 (radius = 40 frames at 5 ms).
        let mut samples = vec![0.4_f32; 4_000];
        for s in &mut samples[1_000..2_000] {
            *s = -0.4;
        }
        let (mut state, path) = edit_state(samples, 8_000, "edge-drag-snap");
        state.selection = Some(Selection {
            start: 900,
            end: 2_400,
        });

        // Dragging the in handle moves only the in edge.
        state.begin_edge_drag(true);
        state.update_edge_drag(1_100);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_100,
                end: 2_400,
            })
        );
        state.update_edge_drag(1_200);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_200,
                end: 2_400,
            }),
            "the out edge stays fixed while the in handle drags"
        );

        // Dragging the out handle moves only the out edge.
        state.begin_edge_drag(false);
        state.update_edge_drag(2_100);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_200,
                end: 2_100,
            })
        );
        state.update_edge_drag(2_050);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_200,
                end: 2_050,
            }),
            "the in edge stays fixed while the out handle drags"
        );

        // Crossing the held edge normalizes the range instead of inverting it.
        state.update_edge_drag(1_100);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_100,
                end: 1_200,
            })
        );

        // Release snaps the dragged edge to the zero crossing within 5 ms (40 frames at 8 kHz).
        state.update_edge_drag(1_012);
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_012,
                end: 1_200,
            })
        );
        assert!(state.finish_edge_drag(false, 5.0), "the in edge snaps");
        assert_eq!(
            state.selection,
            Some(Selection {
                start: 1_000,
                end: 1_200,
            })
        );
        assert_eq!(state.snap_indicator_until, Some(5.0 + SNAP_INDICATOR_SECS));
        assert_eq!(state.edge_drag_fixed, None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn wheel_zoom_at_time_keeps_anchor_under_cursor_and_pan_clamps_bounds() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 10], 8_000, "zoom-pan");
        let anchor = 4.0;
        state.zoom_at_time(true, anchor, 0.35);
        assert_eq!(state.zoom_percent, 200.0);
        assert!(
            (state.view.fraction(anchor) - 0.35).abs() < 1e-9,
            "the anchor stays under the pointer"
        );
        assert!((state.view.span() - 5.0).abs() < 1e-9);

        // A negative delta moves the window earlier, a positive one later (the wheel handler
        // negates its content-moving delta before calling this).
        state.pan_by_secs(-0.5);
        assert!((state.view.start_secs - 1.75).abs() < 1e-9);
        assert!((state.view.end_secs - 6.75).abs() < 1e-9);
        state.pan_by_secs(0.5);
        assert!((state.view.start_secs - 2.25).abs() < 1e-9);

        // Panning stops at the take's ends instead of scrolling past them.
        state.pan_by_secs(-999.0);
        assert_eq!(state.view.start_secs, 0.0);
        assert!((state.view.end_secs - 5.0).abs() < 1e-9);
        state.pan_by_secs(999.0);
        assert!((state.view.start_secs - 5.0).abs() < 1e-9);
        assert!((state.view.end_secs - state.duration_secs).abs() < 1e-9);

        // At Fit there is nothing to pan.
        state.zoom_fit();
        state.pan_by_secs(1.0);
        assert_eq!(state.view, View::full(state.duration_secs));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn truncate_silence_previews_commits_in_one_undo_step_and_restores_audio() {
        // 8 kHz mono: 0.5 s speech, 1.5 s silence, 0.5 s speech, 1.2 s silence, 0.5 s speech.
        let sr = 8_000;
        let speech = |secs: f32| -> Vec<f32> {
            (0..(sr as f32 * secs) as usize)
                .map(|i| (i as f32 * 0.2).sin() * 0.4)
                .collect()
        };
        let silence = |secs: f32| vec![0.0_f32; (sr as f32 * secs) as usize];
        let mut samples = Vec::new();
        samples.extend(speech(0.5));
        samples.extend(silence(1.5));
        samples.extend(speech(0.5));
        samples.extend(silence(1.2));
        samples.extend(speech(0.5));
        let original_len = samples.len();

        let (mut state, path) = edit_state(samples, sr, "truncate-silence");
        state.expand_truncate_silence();
        assert_eq!(
            state.silence_preview_ranges().len(),
            2,
            "both long pauses are previewed"
        );

        let toast = state
            .apply_truncate_silence()
            .expect("truncate silence commits and returns toast copy");
        assert!(toast.contains("Shortened 2 pauses"), "got {toast}");
        state.settle_render();
        assert!(
            state.take_frames() < original_len - sr as usize,
            "both pauses were shortened ({} < {})",
            state.take_frames(),
            original_len
        );

        // One Ctrl+Z restores the entire pre-truncation take.
        assert!(state.undo_step());
        state.settle_render();
        assert_eq!(state.take_frames(), original_len);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn markers_drop_jump_rename_delete_and_m_still_mutes_monitor() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 4], 8_000, "edit-markers");
        let mut tx = Tx::default();
        let key = |s: &str| KeyEvent {
            key: Key::Text(s.into()),
            mods: Default::default(),
        };

        // Drop two markers with `B` at 1 s and 3 s.
        state.seek_frames(8_000);
        assert!(on_key(&mut state, &key("b"), &mut tx));
        state.seek_frames(24_000);
        assert!(on_key(&mut state, &key("B"), &mut tx));
        assert_eq!(state.markers().len(), 2);
        assert_eq!(state.markers()[0].frame, 8_000);
        assert_eq!(state.markers()[1].frame, 24_000);

        // `[` jumps back to Marker 1, `]` jumps forward to Marker 2.
        assert!(on_key(&mut state, &key("["), &mut tx));
        assert_eq!(state.position_frames(), 8_000);
        assert_eq!(state.current_marker_position(), (Some(1), 2));
        assert!(on_key(&mut state, &key("]"), &mut tx));
        assert_eq!(state.position_frames(), 24_000);
        assert_eq!(state.current_marker_position(), (Some(2), 2));

        // `M` stays strictly Mute monitor (EDT-17), never drops a marker.
        assert!(on_key(&mut state, &key("m"), &mut tx));
        assert!(state.monitor_muted());
        assert_eq!(state.markers().len(), 2);

        // Open editor, rename, commit, then delete.
        state.open_marker_editor(0);
        state.marker_label_edit = TextEdit::new("Retake here");
        assert!(state.commit_marker_rename());
        assert_eq!(state.markers()[0].label, "Retake here");

        state.open_marker_editor(1);
        assert!(state.delete_editing_marker());
        assert_eq!(state.markers().len(), 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_markers_panel_selects_many_deletes_them_in_one_step_and_renames_one() {
        let (mut state, path) = edit_state(vec![0.1; 40_000], 8_000, "marker-panel");
        for frame in [8_000, 16_000, 24_000, 32_000] {
            state.seek_frames(frame);
            state.drop_marker().expect("a marker drops");
        }
        let mut tx = Tx::default();
        let key = |s: &str| KeyEvent {
            key: Key::Text(s.into()),
            mods: Default::default(),
        };
        assert!(on_key(&mut state, &key("k"), &mut tx));
        assert!(state.marker_panel_open(), "K opens the panel");
        assert!(on_key(&mut state, &key("K"), &mut tx));
        assert!(!state.marker_panel_open(), "K again hides it");
        state.toggle_marker_panel();
        assert!(state.marker_panel_open());

        // A plain click selects one and moves the playhead; Ctrl adds; Shift takes the range.
        state.select_marker(0, false, false);
        assert_eq!(state.position_frames(), 8_000);
        state.select_marker(2, false, true);
        assert_eq!(state.selected_marker_indices(), [0, 2]);
        state.select_marker(3, true, false);
        assert_eq!(
            state.selected_marker_indices(),
            [2, 3],
            "Shift extends from the last-clicked marker"
        );
        state.select_marker(0, false, false);
        state.select_marker(3, true, false);
        assert_eq!(
            state.selected_marker_indices(),
            [0, 1, 2, 3],
            "range from the anchor"
        );
        state.toggle_select_all_markers();
        assert!(
            state.selected_marker_indices().is_empty(),
            "all selected -> none"
        );
        state.toggle_select_all_markers();
        assert_eq!(state.selected_marker_indices().len(), 4);

        // Several selected: no rename. One selected: rename changes just that label.
        state.select_marker(1, false, false);
        state.marker_panel_edit = TextEdit::new("Retake here");
        assert!(state.rename_selected_marker());
        assert_eq!(state.markers()[1].label, "Retake here");
        assert_eq!(
            state.selected_marker_indices(),
            [1],
            "still selected after rename"
        );

        // Double-click: selects only that marker and queues focus on the rename field.
        state.toggle_select_all_markers();
        state.begin_panel_rename(2);
        assert_eq!(state.selected_marker_indices(), [2]);
        assert!(state.marker_panel_focus_pending);

        // Delete the selection as one undo step.
        state.select_marker(0, false, false);
        state.select_marker(2, false, true);
        assert_eq!(state.delete_selected_markers(), 2);
        assert_eq!(state.markers().len(), 2);
        assert!(state.selected_marker_indices().is_empty());
        assert!(state.undo_step());
        assert_eq!(state.markers().len(), 4, "one undo restores both");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn normalize_applies_the_level_the_slider_chose() {
        let (mut state, path) = edit_state(vec![0.25; 8_000], 8_000, "normalize-level");
        assert_eq!(
            state.normalize_db, NORMALIZE_TARGET_DB,
            "default is -1 dBFS"
        );
        state.toggle_normalize_menu();
        assert!(state.normalize_menu, "the button opens the popover");
        state.set_normalize_db(-6.3);
        assert_eq!(state.normalize_db, -6.5, "snaps to the 0.5 dB step");
        state.set_normalize_db(5.0);
        assert_eq!(state.normalize_db, NORMALIZE_MAX_DB);
        state.set_normalize_db(-6.0);
        let message = state
            .apply_action(EditAction::Normalize)
            .expect("normalize runs");
        assert_eq!(message, "Normalized to -6.0 dBFS");
        let samples = rendered_samples(&state);
        let peak = samples
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        assert!(
            (peak - db_to_linear(-6.0)).abs() < 0.01,
            "peak {peak} should sit at -6 dBFS"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_preset_bar_highlights_the_preset_the_draft_still_matches() {
        let (mut state, path) = edit_state(vec![0.1; 8_000], 8_000, "edit-preset-highlight");
        state.open_cleanup();
        for (index, preset) in CleanupPreset::ALL.iter().copied().enumerate() {
            state.apply_cleanup_preset(preset);
            assert_eq!(state.active_cleanup_preset(), Some(index));
        }
        // Editing a row by hand no longer matches any preset.
        state.cleanup_draft.noise_db -= 1.0;
        assert_eq!(state.active_cleanup_preset(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dropping_a_marker_between_two_keeps_positions() {
        let (mut state, path) = edit_state(vec![0.1; 8_000 * 3], 8_000, "edit-marker-between");

        state.seek_frames(8_000);
        assert_eq!(state.drop_marker(), Some(0));
        state.seek_frames(24_000);
        assert_eq!(state.drop_marker(), Some(1));
        state.seek_frames(16_000);
        assert_eq!(state.drop_marker(), Some(1));

        let pins: Vec<(usize, &str)> = state
            .markers()
            .iter()
            .map(|marker| (marker.frame, marker.label.as_str()))
            .collect();
        assert_eq!(
            pins,
            vec![
                (8_000, "Marker 1"),
                (16_000, "Marker 3"),
                (24_000, "Marker 2"),
            ],
            "existing pins keep their frames and labels; only the new pin appears"
        );

        // Dropping again on the same spot is refused.
        assert_eq!(state.drop_marker(), None);
        assert_eq!(state.markers().len(), 3);

        let _ = std::fs::remove_file(&path);
    }
}

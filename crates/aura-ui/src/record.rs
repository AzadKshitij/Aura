//! The Record screen: one take, written straight to disk.
//!
//! Layout follows `docs/aura/02-design-contract.md` and the Stitch Record screen: the app-drawn
//! title bar, an input pill naming the live device, a 64 pt mono timecode, a level meter, the
//! vermilion record button and one quiet status line.
//!
//! # Stream lifetime
//!
//! The capture stream is opened **once**, at startup, and reused for every take. Opening at
//! startup is what lets the input pill name the real device while idle; `Recorder` has no
//! resume path, so reopening per take would also mean dropping and rebuilding the stream each
//! time. A take therefore creates only a [`WavWriter`]; before it starts the ring is drained so
//! audio captured between takes never leaks into the new file. `Recorder::stop` is never called
//! between takes; dropping the window stops the stream.
//!
//! Elapsed time comes from the device's captured frame count (REC-07), not wall time, so a
//! stalled input cannot make the timecode run ahead of the audio on disk.
//!
//! Takes land in `Documents\Aura Recordings` (MOD-01) as `take-NNNN.wav`, with the next free
//! number chosen by scanning the folder. Automated runs can redirect the folder with the
//! `AURA_RECORDINGS_DIR` environment variable, so they never write into a person's Documents.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aura_io::{WavFormat, WavWriter};
use aura_record::{InputDeviceInfo, Level, RecordError, Recorder, list_input_devices};
use aura_wave::LivePeaks;
use rune::color::Color;
use rune::{Align, Cx, El, Key, KeyEvent, Shape, Side, Tx, canvas, col, el, row, text};

use crate::components::{
    ChipTone, button_icon, button_secondary, button_with_icon, chip as chip_component, segmented,
    title_bar, title_bar_with,
};
use crate::edit;
use crate::icons::{Glyph, icon, icon_at};
use crate::library;
use crate::theme::{MOTION, Theme, appearance_index, initial_dark, radius, space};
use crate::timecode::{format_khz, format_timecode, seconds_to_tenths};

/// Meter track width in points.
const METER_WIDTH: f32 = 320.0;
/// Timecode refresh rate while recording.
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Seconds of recorded audio between header patches: the most a killed app can lose (Slice 17A).
const RECORDING_CHECKPOINT_SECS: f64 = 1.0;
/// REC-11: a shorter take is discarded.
const MIN_TAKE_SECONDS: f64 = 0.5;
/// REC-09: how long a lost input keeps the take open before the stream ends it.
const INPUT_LOSS_GRACE: f64 = 5.0;
/// REC-09 banner copy.
const INPUT_LOST: &str = "Input disconnected — recording silence";
/// Settings file storing the user's preferred input device ID (REC-01).
const INPUT_DEVICE_FILE_NAME: &str = "input-device.txt";
/// Live waveform horizontal scale: 120 pt/s (REC-06).
const LIVE_WAVE_PX_PER_SEC: f64 = 120.0;
/// Live waveform head anchor fraction once the take scrolls past it (REC-06: 70%).
const LIVE_WAVE_HEAD_FRACTION: f64 = 0.70;
/// Fallback height for the live waveform canvas before the first layout pass.
const LIVE_WAVE_FALLBACK_HEIGHT: f32 = 340.0;
/// How long the meter's peak-hold tick stays put before it starts decaying (Slice 8).
const PEAK_HOLD_SECS: f64 = 1.2;
/// The peak-hold tick's decay per poll once its hold has expired (Slice 8).
const PEAK_DECAY: f32 = 0.88;
/// Where the meter's green zone ends, in dBFS (Slice 8: amber starts at `−12 dB`).
const METER_GREEN_END_DB: f32 = -12.0;
/// Where the meter's red zone starts, in dBFS (Slice 8: `−3 dB`).
const METER_RED_START_DB: f32 = -3.0;

/// Which part of a take's life the screen is showing.
#[derive(Debug)]
enum Status {
    /// Nothing recorded in this window yet.
    Idle,
    /// Frames are being written to the active take.
    Recording,
    /// A take is open, held paused while the live meter stays active.
    Paused,
    /// The take was finalized; the time, file name, path and any markers stay on screen.
    Saved {
        seconds: f64,
        file: String,
        path: PathBuf,
        markers: Vec<aura_doc::Marker>,
    },
    /// Input opening or writing failed. Carries the real message.
    Failed(String),
}

/// An in-flight take. The writer is created per take; the stream is not.
struct Take {
    writer: WavWriter,
    path: PathBuf,
    name: String,
    sample_rate: u32,
    /// Incremental min/max peaks fed during capture for the live scrolling waveform (REC-06).
    live_peaks: LivePeaks,
    /// Frame indices where a paused take was resumed, rendered as subtle seam hairlines.
    pause_seams: Vec<usize>,
    /// Bookmarks dropped during recording (`B` or `Marker`), handed off to Edit on stop.
    markers: Vec<aura_doc::Marker>,
}

/// State for the Record window.
pub struct State {
    /// The clicked theme choice, or `None` to follow the system.
    dark: Option<bool>,
    recorder: Option<Recorder>,
    /// Stable ID of the user's chosen input device (REC-01), or `None` for OS default.
    selected_device_id: Option<String>,
    take: Option<Take>,
    status: Status,
    /// An inline, non-modal message from launch (an explicit project that could not be opened).
    notice: Option<String>,
    level: Level,
    /// The decaying peak-hold value drawn as the meter's tick (Slice 8).
    peak_hold: f32,
    /// Frame clock until which `peak_hold` holds before it starts decaying (Slice 8).
    peak_hold_until: f64,
    /// Whether the input reached full scale since the last clear (Slice 8).
    clipped: bool,
    /// The `Discard & retake` confirmation is up (Slice 8).
    retake_confirm_open: bool,
    /// Frame clock when `Recorder::is_running` first went false during the active take.
    input_lost_since: Option<f64>,
    /// The input device picker popover is up (REC-01).
    device_menu_open: bool,
    /// Devices listed when the input picker opened or refreshed.
    input_devices: Vec<InputDeviceInfo>,
    /// Error from the last device enumeration, if any.
    device_list_error: Option<String>,
    /// The `···` overflow menu is up (REC-12).
    menu_open: bool,
    /// The newest projects, loaded when the menu opens, for its Recent section.
    recent: Vec<library::RecentEntry>,
    /// The `About Aura` sheet is up.
    about_open: bool,
    /// The keyboard map sheet is up.
    shortcuts_open: bool,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        let saved_device = if rune::is_headless() {
            None
        } else {
            load_saved_device_from(&input_device_file())
        };
        let mut state = Self {
            dark: initial_dark(),
            recorder: None,
            selected_device_id: saved_device,
            take: None,
            status: Status::Idle,
            notice: None,
            level: Level::default(),
            peak_hold: 0.0,
            peak_hold_until: 0.0,
            clipped: false,
            retake_confirm_open: false,
            input_lost_since: None,
            device_menu_open: false,
            input_devices: Vec::new(),
            device_list_error: None,
            menu_open: false,
            recent: Vec::new(),
            about_open: false,
            shortcuts_open: false,
        };
        // A headless snapshot has no one to record for and must not grab the microphone.
        if !rune::is_headless() {
            state.open_input();
        }
        state
    }

    /// Open the `···` overflow (REC-12), loading the Recent section from the project folders.
    pub fn open_menu(&mut self) {
        self.device_menu_open = false;
        self.menu_open = true;
        self.about_open = false;
        self.shortcuts_open = false;
        self.recent = library::recent_projects(5);
    }

    /// Toggle the anchored input device picker (REC-01). Disabled while recording.
    pub fn toggle_device_menu(&mut self) {
        if self.is_recording() {
            return;
        }
        if self.device_menu_open {
            self.device_menu_open = false;
        } else {
            self.close_overlays();
            self.device_menu_open = true;
            self.refresh_input_devices();
        }
    }

    /// Re-query the host for available input devices (REC-01 `Refresh`).
    pub fn refresh_input_devices(&mut self) {
        match list_input_devices() {
            Ok(devices) => {
                self.input_devices = devices;
                self.device_list_error = None;
            }
            Err(error) => {
                self.input_devices.clear();
                self.device_list_error = Some(error.to_string());
            }
        }
    }

    /// Switch the live input stream to `device_id` while idle and remember the choice (REC-01).
    pub fn select_input_device(&mut self, device_id: String) {
        if self.is_recording() {
            return;
        }
        self.device_menu_open = false;
        if self.recorder.as_ref().and_then(Recorder::device_id) == Some(device_id.as_str())
            && self.recorder.as_ref().is_some_and(Recorder::is_running)
        {
            return;
        }
        self.input_lost_since = None;
        self.recorder = None;
        match Recorder::open_device(&device_id) {
            Ok(recorder) => {
                self.recorder = Some(recorder);
                self.selected_device_id = Some(device_id.clone());
                let _ = save_device_to(&input_device_file(), &device_id);
                if matches!(self.status, Status::Failed(_)) {
                    self.status = Status::Idle;
                }
            }
            Err(error) => {
                self.status = Status::Failed(error.to_string());
            }
        }
    }

    /// Close the device picker, the overflow menu, the keyboard map and About, whichever are up.
    pub fn close_overlays(&mut self) {
        self.device_menu_open = false;
        self.menu_open = false;
        self.about_open = false;
        self.shortcuts_open = false;
    }

    /// Whether a take is active right now (recording or paused), so an open, drop or device
    /// change must wait until it finishes.
    pub(crate) fn is_recording(&self) -> bool {
        matches!(self.status, Status::Recording | Status::Paused)
    }

    /// Whether the active take is paused.
    pub fn is_paused(&self) -> bool {
        matches!(self.status, Status::Paused)
    }

    /// Whether any menu or sheet is over the Record page.
    fn overlay_open(&self) -> bool {
        self.device_menu_open || self.menu_open || self.about_open || self.shortcuts_open
    }

    /// Show the keyboard map from the menu.
    fn open_shortcuts(&mut self) {
        self.device_menu_open = false;
        self.menu_open = false;
        self.about_open = false;
        self.shortcuts_open = true;
    }

    /// Show the About sheet from the menu.
    fn open_about(&mut self) {
        self.device_menu_open = false;
        self.menu_open = false;
        self.shortcuts_open = false;
        self.about_open = true;
    }

    /// Show a launch problem (a project that would not load) inline on Record, never a modal.
    pub fn set_notice(&mut self, message: String) {
        self.notice = Some(message);
    }

    /// Apply an appearance chosen in the shell (Slice 10): the record page repaints in it.
    pub fn set_dark(&mut self, dark: Option<bool>) {
        self.dark = dark;
    }

    /// The launch notice, for the UI and tests.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Open the preferred input (falling back to the OS default if disconnected), or record
    /// the real failure for the inline error row.
    fn open_input(&mut self) {
        self.input_lost_since = None;
        let result = match self.selected_device_id.as_deref() {
            Some(id) => match Recorder::open_device(id) {
                Ok(recorder) => Ok(recorder),
                Err(RecordError::DeviceNotFound { .. }) => {
                    self.selected_device_id = None;
                    Recorder::new()
                }
                Err(error) => Err(error),
            },
            None => Recorder::new(),
        };
        match result {
            Ok(recorder) => {
                self.recorder = Some(recorder);
                if matches!(self.status, Status::Failed(_)) {
                    self.status = Status::Idle;
                }
            }
            Err(error) => {
                self.recorder = None;
                self.status = Status::Failed(error.to_string());
            }
        }
    }

    /// Recover from an inline error. A failed save with a live device just clears the error;
    /// only a missing or stopped input reopens the stream.
    fn retry(&mut self) {
        if self.recorder.as_ref().is_some_and(Recorder::is_running) {
            if matches!(self.status, Status::Failed(_)) {
                self.status = Status::Idle;
            }
            return;
        }
        self.open_input();
    }

    /// The live device name, or an honest placeholder when no stream exists.
    fn device_name(&self) -> &str {
        self.recorder
            .as_ref()
            .map_or("No input device", Recorder::device_name)
    }

    /// Seconds recorded into the active take so far (frozen while paused).
    fn elapsed(&self) -> f64 {
        let Some(take) = &self.take else {
            return 0.0;
        };
        written_seconds(take.writer.frames_written(), take.sample_rate)
    }

    /// The timecode to draw: live while recording/paused, the saved length after a stop, else zero.
    fn display_seconds(&self) -> f64 {
        match &self.status {
            Status::Recording | Status::Paused => self.elapsed(),
            Status::Saved { seconds, .. } => *seconds,
            Status::Idle | Status::Failed(_) => 0.0,
        }
    }

    /// Space or the button: start a take, or finish the active one (even while paused).
    fn toggle(&mut self) {
        match self.status {
            Status::Recording | Status::Paused => self.stop(),
            _ => self.start(),
        }
    }

    /// `P` or the Pause/Resume button: pause or resume an active take without closing the WAV.
    pub fn toggle_pause(&mut self) {
        match self.status {
            Status::Recording => {
                // Flush the buffered frames recorded up to this instant before pausing.
                if let (Some(take), Some(recorder)) = (self.take.as_mut(), self.recorder.as_mut()) {
                    let mut write_error = None;
                    recorder.poll(&mut |samples| {
                        if write_error.is_none() {
                            if let Err(error) = take.writer.write(samples) {
                                write_error = Some(error.to_string());
                            } else {
                                take.live_peaks.push(samples);
                            }
                        }
                    });
                    if let Some(error) = write_error {
                        let name = take.name.clone();
                        self.fail(format!("could not save {name}: {error}"));
                        return;
                    }
                }
                self.input_lost_since = None;
                self.status = Status::Paused;
            }
            Status::Paused => {
                // Discard audio buffered during pause and mark a seam on the live waveform.
                if let Some(recorder) = self.recorder.as_mut() {
                    recorder.poll(&mut |_| {});
                }
                if let Some(take) = self.take.as_mut() {
                    let seam = take.live_peaks.frames();
                    if seam > 0 && take.pause_seams.last().copied() != Some(seam) {
                        take.pause_seams.push(seam);
                    }
                }
                self.input_lost_since = None;
                self.status = Status::Recording;
            }
            _ => {}
        }
    }

    /// Begin a take: ensure the input, drain stale audio, then create the WAV.
    fn start(&mut self) {
        if self.take.is_some() {
            return;
        }
        self.device_menu_open = false;
        self.notice = None;
        // A stream that died while idle cannot record: reopen it before the next take.
        if !self.recorder.as_ref().is_some_and(Recorder::is_running) {
            self.recorder = None;
            self.open_input();
        }
        let Some(sample_rate) = self.recorder.as_ref().map(Recorder::sample_rate) else {
            return;
        };

        // Discard anything captured while idle, and clear the held peak, so the take starts at
        // its first frame.
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.poll(&mut |_| {});
        }
        let _ = self.recorder.as_ref().map(Recorder::level);

        let dir = recordings_dir();
        let _ = fs::create_dir_all(&dir);
        let number = next_take_number(existing_take_numbers(&dir));
        let name = take_file_name(number);
        let path = dir.join(&name);

        match WavWriter::create(&path, sample_rate, 1, WavFormat::Pcm16) {
            // The header is patched every second so a killed app keeps the take (Slice 17A).
            Ok(writer) => {
                let writer = writer.checkpoint_every(RECORDING_CHECKPOINT_SECS);
                self.take = Some(Take {
                    writer,
                    path,
                    name,
                    sample_rate,
                    live_peaks: LivePeaks::new(sample_rate),
                    pause_seams: Vec::new(),
                    markers: Vec::new(),
                });
                self.status = Status::Recording;
                self.level = Level::default();
                // A fresh take starts with a clean meter and clip latch (Slice 8): the
                // previous take's badge must not read as this take clipping.
                self.peak_hold = 0.0;
                self.peak_hold_until = 0.0;
                self.clipped = false;
                if let Some(recorder) = self.recorder.as_ref() {
                    recorder.reset_clip();
                }
                self.input_lost_since = None;
            }
            Err(error) => {
                // `create` may have made the file before the header write failed; remove it so
                // the number is free again.
                let _ = fs::remove_file(&path);
                self.status =
                    Status::Failed(format!("could not create {}: {error}", path.display()));
            }
        }
    }

    /// Finish the active take: drain the tail, patch the WAV sizes, then report it.
    fn stop(&mut self) {
        // Slice 8: ending the take also ends the retake confirmation, so its popover can
        // never float over the Saved screen.
        self.retake_confirm_open = false;
        let was_recording = matches!(self.status, Status::Recording);
        let Some(mut take) = self.take.take() else {
            return;
        };
        self.input_lost_since = None;

        let mut write_error = None;
        if was_recording && let Some(recorder) = self.recorder.as_mut() {
            let writer = &mut take.writer;
            recorder.poll(&mut |samples| {
                if write_error.is_none()
                    && let Err(error) = writer.write(samples)
                {
                    write_error = Some(error.to_string());
                }
            });
        }

        // The saved length is what reached the file, not what the device captured: dropped
        // frames are not in the WAV.
        let frames = take.writer.frames_written();
        let seconds = written_seconds(frames, take.sample_rate);

        if let Some(error) = write_error {
            let message = format!("could not save {}: {error}", take.name);
            self.abandon(take, message);
            return;
        }
        if is_short_take(frames, take.sample_rate) {
            drop(take.writer);
            let _ = fs::remove_file(&take.path);
            self.status = Status::Failed("Too short, try again".to_owned());
            self.level = Level::default();
            return;
        }

        let path = take.path.clone();
        let markers = take.markers;
        match take.writer.finish() {
            Ok(()) => {
                self.status = Status::Saved {
                    seconds,
                    file: take.name,
                    path,
                    markers,
                };
            }
            Err(error) => {
                let _ = fs::remove_file(&take.path);
                self.status = Status::Failed(format!("could not save {}: {error}", take.name));
            }
        }
        self.level = Level::default();
    }

    /// Delete the active take and start a fresh one (Slice 8 `Discard & retake`).
    ///
    /// The confirmed twin of `Esc`, which still stops and keeps the take (D-04):
    /// this drops the writer, removes the partial WAV so the folder stays clean,
    /// resets the meter and starts a new take. Without an input there is nothing
    /// to start, so the screen simply returns to Idle.
    pub fn discard_and_retake(&mut self) {
        self.retake_confirm_open = false;
        let Some(take) = self.take.take() else {
            self.status = Status::Idle;
            return;
        };
        // Windows cannot delete a file the writer still holds open.
        drop(take.writer);
        let _ = fs::remove_file(&take.path);

        self.status = Status::Idle;
        self.level = Level::default();
        self.peak_hold = 0.0;
        self.peak_hold_until = 0.0;
        self.clipped = false;
        self.input_lost_since = None;
        if let Some(recorder) = self.recorder.as_ref() {
            recorder.reset_clip();
        }
        if self.recorder.is_some() {
            self.start();
        }
    }

    /// Fold the newest level into the decaying peak-hold tick and the clip latch (Slice 8).
    ///
    /// A new loudest peak raises the hold and restarts its 1.2 s window; once that
    /// window passes without a louder peak the hold decays by 12% per poll. The clip
    /// latch comes from the recorder, so a block between two reads is never missed.
    fn update_meter(&mut self, now: f64) {
        let peak = self.level.peak;
        if peak >= self.peak_hold {
            self.peak_hold = peak;
            self.peak_hold_until = now + PEAK_HOLD_SECS;
        } else if now > self.peak_hold_until {
            self.peak_hold *= PEAK_DECAY;
        }
        self.clipped |= self.recorder.as_ref().is_some_and(Recorder::is_clipped) || peak >= 1.0;
    }

    /// Clear the clip latch and its hold, for the clickable `CLIP` pill (Slice 8).
    pub fn clear_clip(&mut self) {
        self.clipped = false;
        self.peak_hold = 0.0;
        self.peak_hold_until = 0.0;
        if let Some(recorder) = self.recorder.as_ref() {
            recorder.reset_clip();
        }
    }

    /// Drop a bookmark at the current recording position (`B` or `Marker` button).
    pub fn drop_marker(&mut self) {
        if !self.is_recording() {
            return;
        }
        let Some(take) = self.take.as_mut() else {
            return;
        };
        let frame = take.writer.frames_written();
        if take.markers.iter().any(|marker| marker.frame == frame) {
            return;
        }
        let label = format!("Marker {}", take.markers.len() + 1);
        take.markers.push(aura_doc::Marker { frame, label });
    }

    /// Keep a valid partial take when possible, otherwise remove the file, then report the
    /// failure. A removed file frees its number for the next take.
    fn abandon(&mut self, take: Take, message: String) {
        let frames = take.writer.frames_written();
        let finished = if frames > 0 {
            take.writer.finish().is_ok()
        } else {
            drop(take.writer);
            false
        };
        if !finished {
            let _ = fs::remove_file(&take.path);
        }
        self.status = Status::Failed(message);
        self.level = Level::default();
    }

    /// The path of the take just saved, so the app can open it on the Edit screen.
    pub fn saved_take(&self) -> Option<&Path> {
        match &self.status {
            Status::Saved { path, .. } => Some(path),
            _ => None,
        }
    }

    /// Any markers dropped during the take just saved, for handoff to the Edit screen.
    pub fn saved_take_markers(&self) -> Vec<aura_doc::Marker> {
        match &self.status {
            Status::Saved { markers, .. } => markers.clone(),
            _ => Vec::new(),
        }
    }

    /// Abandon the active take after a write failure and surface the message.
    fn fail(&mut self, message: String) {
        self.input_lost_since = None;
        match self.take.take() {
            Some(take) => self.abandon(take, message),
            None => {
                self.status = Status::Failed(message);
                self.level = Level::default();
            }
        }
    }
}

/// Poll the recorder every frame while recording or paused (REC-06/REC-09).
pub fn poll(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    let paused = matches!(state.status, Status::Paused);
    if !matches!(state.status, Status::Recording | Status::Paused) {
        return false;
    }

    let running = state.recorder.as_ref().is_some_and(Recorder::is_running);
    if paused {
        state.input_lost_since = None;
        if let Some(recorder) = state.recorder.as_mut() {
            state.level = if running {
                recorder.level()
            } else {
                Level::default()
            };
            // Drain and discard mic frames while paused so the ring never fills up.
            recorder.poll(&mut |_| {});
        }
        // Slice 8: the meter keeps moving while paused, so a clip latches here too.
        state.update_meter(now);
        tx.wake_after(FRAME_INTERVAL);
        return true;
    }

    if running {
        state.input_lost_since = None;
    } else if state.input_lost_since.is_none() {
        state.input_lost_since = Some(now);
    }

    // REC-09: five seconds of a lost input, then stop and keep whatever was captured.
    if let Some(since) = state.input_lost_since
        && input_loss_expired(since, now)
    {
        state.stop();
        return true;
    }

    // Slice 8: read this frame's level and fold it into the peak-hold and clip latch
    // before the writer borrow below starts, so a clipped frame is never missed.
    state.level = if running {
        state
            .recorder
            .as_ref()
            .map_or(Level::default(), Recorder::level)
    } else {
        Level::default()
    };
    state.update_meter(now);

    let Some(take) = state.take.as_mut() else {
        state.status = Status::Failed("the recording state was lost".to_owned());
        return true;
    };
    let Some(recorder) = state.recorder.as_mut() else {
        tx.wake_after(FRAME_INTERVAL);
        return true;
    };

    let mut write_error = None;
    recorder.poll(&mut |samples| {
        if write_error.is_none() {
            if let Err(error) = take.writer.write(samples) {
                write_error = Some(error.to_string());
            } else {
                take.live_peaks.push(samples);
            }
        }
    });

    if let Some(error) = write_error {
        let message = format!("could not save {}: {error}", take.name);
        state.fail(message);
        return true;
    }

    tx.wake_after(FRAME_INTERVAL);
    true
}

/// `Space` toggles recording; `P` pauses/resumes; `Esc` stops and keeps the take (REC-07/REC-08).
pub fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.text_focused() {
        return false;
    }
    let bare = !event.mods.cmd
        && !event.mods.ctrl
        && !event.mods.alt
        && !event.mods.logo
        && !event.mods.shift;

    // REC-12: an open menu or sheet closes first, before Esc stops the take.
    if matches!(event.key, Key::Escape) && bare && state.overlay_open() {
        if !tx.key_repeat() {
            state.close_overlays();
        }
        return true;
    }

    // Slice 8: Esc dismisses the retake confirmation and keeps the take; only a
    // second Esc (or the stop button) ends it (D-04).
    if matches!(event.key, Key::Escape) && bare && state.retake_confirm_open {
        if !tx.key_repeat() {
            state.retake_confirm_open = false;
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
        Key::Text(typed) if typed.eq_ignore_ascii_case("p") && bare && state.is_recording() => {
            if !tx.key_repeat() {
                state.toggle_pause();
            }
            true
        }
        Key::Text(typed) if typed.eq_ignore_ascii_case("b") && bare && state.is_recording() => {
            if !tx.key_repeat() {
                state.drop_marker();
            }
            true
        }
        Key::Escape if bare && state.is_recording() => {
            state.stop();
            true
        }
        _ => false,
    }
}

/// A window that can show the Record screen: the record state itself, or the app shell.
pub trait Host: 'static {
    /// The record state, when the Record screen owns the window.
    fn record_state(&self) -> Option<&State>;
    /// The record state mutably, when the Record screen owns the window.
    fn record_state_mut(&mut self) -> Option<&mut State>;
    /// Open a file the person picked or dropped. The app shell replaces the screen with the
    /// opening take; a host that only draws Record ignores it.
    fn open_path(&mut self, _path: PathBuf) {}
    /// Choose the appearance (`System / Light / Dark`); the app shell repaints and remembers it.
    fn set_theme(&mut self, _dark: Option<bool>) {}
    /// The appearance currently chosen, or `None` for System, for the `Appearance` switch.
    fn theme_choice(&self) -> Option<bool> {
        None
    }
}

impl Host for State {
    fn record_state(&self) -> Option<&State> {
        Some(self)
    }

    fn record_state_mut(&mut self) -> Option<&mut State> {
        Some(self)
    }
}

/// One scroll-free Record page.
pub fn view<S: Host>(shell: &S, cx: &mut Cx<S>) -> El {
    let Some(state) = shell.record_state() else {
        return el();
    };
    let dark = state.dark.unwrap_or(cx.system_dark());
    let theme = Theme::of(dark);

    let monitor = match &state.recorder {
        Some(recorder) => format!("MONO · {}", format_khz(recorder.sample_rate())),
        None => "MONO".to_owned(),
    };
    let trailing = row()
        .gap(space::SM)
        .child(chip_component(&theme, ChipTone::Neutral, &monitor, false))
        .child(
            button_icon(&theme, Glyph::More, "More", None, state.is_recording())
                .key("record-overflow")
                .on_press(|s: &mut S| {
                    if let Some(state) = s.record_state_mut() {
                        state.open_menu();
                    }
                }),
        );
    let bar = if state.is_recording() {
        let (dot_color, chip_label, fill) = if state.is_paused() {
            (theme.warning, "Paused", theme.warning_tint)
        } else {
            (theme.signal, "Recording", theme.selection_tint)
        };
        let status_chip = row()
            .h(24.0)
            .px(space::SM + 2.0)
            .gap(space::SM - 2.0)
            .radius(radius::FULL)
            .center_y()
            .fill(fill)
            .role("status")
            .label(chip_label)
            .child(el().size(6.0, 6.0).radius(radius::FULL).fill(dot_color))
            .child(
                text(chip_label)
                    .nowrap()
                    .font(theme.ui(12.0, 500.0))
                    .color(dot_color),
            );
        title_bar_with::<S>(
            &theme,
            cx.is_maximized(),
            vec![status_chip],
            vec![trailing],
            true,
        )
    } else {
        title_bar::<S>(&theme, cx.is_maximized(), trailing, true)
    };

    let content = if let Some(take) = state.take.as_ref().filter(|_| state.is_recording()) {
        live_recording_body::<S>(&theme, state, take, cx)
    } else {
        col()
            .w_full()
            .grow(1.0)
            .items_center()
            .justify_center()
            .gap(space::XL)
            .child(input_pill::<S>(&theme, state))
            .child(
                col()
                    .items_center()
                    .gap(space::MD)
                    .child(
                        text(format_timecode(state.display_seconds()))
                            .nowrap()
                            .font(theme.mono(64.0, 500.0))
                            .color(theme.text),
                    )
                    .child(level_meter::<S>(&theme, state)),
            )
            .child(record_button::<S>(&theme, state))
            .child(status_area::<S>(&theme, state))
    };

    let mut root = col()
        .w_full()
        .h_full()
        .fill(theme.canvas)
        .child(bar)
        .child(content);
    // Slice 8: the retake confirmation, over the page and anchored above its button.
    if state.retake_confirm_open {
        root = root
            .child(retake_scrim::<S>(&theme))
            .child(retake_popover::<S>(state, &theme));
    }
    // REC-01: the input device picker popover, anchored under the input pill.
    if state.device_menu_open {
        root = root
            .child(device_menu_scrim::<S>(&theme))
            .child(device_menu_popover::<S>(state, &theme));
    }
    // REC-12: the menu, then the map and About over it, in the order they open.
    if state.menu_open {
        root = root.child(menu_scrim::<S>(&theme)).child(menu_popover::<S>(
            state,
            &theme,
            shell.theme_choice(),
        ));
    }
    if state.shortcuts_open {
        root = root
            .child(sheet_scrim())
            .child(shortcuts_layer::<S>(&theme));
    }
    if state.about_open {
        root = root.child(sheet_scrim()).child(about_layer::<S>(&theme));
    }
    root
}

/// A transparent cover that closes the overflow on a press anywhere else.
fn menu_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.menu_open = false;
            }
        })
}

/// The 20% dim under the keyboard map and About, as on Edit's sheets: it leaves the 56 pt title
/// bar readable, and black dims in both themes.
fn sheet_scrim() -> El {
    el().pin(Some(0.0), Some(56.0), Some(0.0), Some(0.0))
        .fill(Color::BLACK.alpha(0.20))
}

/// The `···` overflow (REC-12): open a recording, the recent projects, the appearance, the
/// keyboard map and About. Anchored under its trigger in the title bar.
fn menu_popover<S: Host>(state: &State, t: &Theme, theme_choice: Option<bool>) -> El {
    let mut list = col().w(236.0).gap(2.0);
    list = list.child(menu_entry::<S>(
        t,
        Glyph::Folder,
        "Open recording…",
        "record-open",
        true,
        |s, tx| {
            if let Some(state) = s.record_state_mut() {
                state.menu_open = false;
            }
            tx.open_file(
                crate::window::open_dialog_options(),
                |s: &mut S, result, _| match result {
                    Ok(Some(path)) => {
                        if let Some(state) = s.record_state_mut() {
                            state.close_overlays();
                        }
                        s.open_path(path);
                    }
                    Ok(None) => {}
                    Err(message) => {
                        if let Some(state) = s.record_state_mut() {
                            state.set_notice(message.to_string());
                        }
                    }
                },
            );
        },
    ));
    list = list.child(menu_label(t, "Recent"));
    if state.recent.is_empty() {
        list = list.child(menu_entry::<S>(
            t,
            Glyph::File,
            "No recent projects",
            "record-recent-empty",
            false,
            |_, _| {},
        ));
    } else {
        for (index, entry) in state.recent.iter().take(5).enumerate() {
            let path = entry.project_file.clone();
            let key = format!("record-recent-{index}");
            list = list.child(recent_row::<S>(t, entry, &key, move |s, _| {
                if let Some(state) = s.record_state_mut() {
                    state.close_overlays();
                }
                s.open_path(path.clone());
            }));
        }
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
        .child(menu_entry::<S>(
            t,
            Glyph::Help,
            "Keyboard shortcuts",
            "record-shortcuts",
            true,
            |s, _| {
                if let Some(state) = s.record_state_mut() {
                    state.open_shortcuts();
                }
            },
        ))
        .child(menu_entry::<S>(
            t,
            Glyph::File,
            "About",
            "record-about",
            true,
            |s, _| {
                if let Some(state) = s.record_state_mut() {
                    state.open_about();
                }
            },
        ));
    crate::components::popover(t, list).w(252.0).anchored(
        "record-overflow",
        Side::Bottom,
        Align::End,
        6.0,
    )
}

/// One 40 pt menu row: a leading glyph and a label, hovered in the subtle surface.
fn menu_entry<S: Host>(
    t: &Theme,
    glyph: Glyph,
    label: &str,
    key: &str,
    enabled: bool,
    action: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mut body = row()
        .key(key)
        .h(40.0)
        .w_full()
        .px(space::SM)
        .gap(space::SM)
        .center_y()
        .radius(radius::SM)
        .fill(t.surface.alpha(0.0))
        .role("button")
        .label(label)
        .child(icon(glyph, t.text).offset(0.0, -0.5))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if enabled {
        body = body
            .hover_fill(t.surface_subtle)
            .press_fill(t.neutral_90)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .on_press_tx(action);
    } else {
        body = body.disabled(true).opacity(0.4);
    }
    body
}

/// A section title inside the menu.
fn menu_label(t: &Theme, label: &str) -> El {
    row().h(24.0).w_full().px(space::SM).items_center().child(
        text(label)
            .nowrap()
            .font(t.mono(11.0, 600.0))
            .color(t.text_muted),
    )
}

/// The folder a recent project lives in, for the row's second line (IMP-05: "each with its name
/// and folder").
fn recent_folder(entry: &library::RecentEntry) -> Option<String> {
    entry
        .project_file
        .parent()
        .map(|folder| folder.to_string_lossy().into_owned())
        .filter(|folder| !folder.is_empty())
}

/// A recent row's accessible label: the project's name and the folder it lives in.
fn recent_label(entry: &library::RecentEntry) -> String {
    match recent_folder(entry) {
        Some(folder) => format!("{} — {folder}", entry.name),
        None => entry.name.clone(),
    }
}

/// One Recent row: the project's name over the folder it lives in, opening the project (IMP-05).
fn recent_row<S: Host>(
    t: &Theme,
    entry: &library::RecentEntry,
    key: &str,
    action: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let folder = recent_folder(entry);
    row()
        .key(key)
        .h(48.0)
        .w_full()
        .px(space::SM)
        .gap(space::SM)
        .center_y()
        .radius(radius::SM)
        .fill(t.surface.alpha(0.0))
        .role("button")
        .label(recent_label(entry))
        .child(icon(Glyph::File, t.text).offset(0.0, -0.5))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(entry.name.clone())
                        .nowrap()
                        .truncate()
                        .font(t.ui(14.0, 500.0))
                        .color(t.text),
                )
                .children(folder.map(|folder| {
                    // A path reads at both ends: the drive stays, and so does the folder that
                    // tells two projects apart.
                    text(folder)
                        .nowrap()
                        .truncate_middle()
                        .font(t.ui(12.0, 500.0))
                        .color(t.text_muted)
                })),
        )
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .on_press_tx(action)
}

/// A hairline between menu groups.
fn menu_divider(t: &Theme) -> El {
    el().w_full().h(1.0).my(space::XS).fill(t.hairline)
}

/// The keyboard map over Record: the same sheet Edit shows (S12a), closed by its X, Esc or a
/// press on the dim.
fn shortcuts_layer<S: Host>(t: &Theme) -> El {
    let close =
        button_icon(t, Glyph::Close, "Close shortcuts", None, false).on_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.close_overlays();
            }
        });
    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(edit::shortcuts_sheet(t, close).modal(true, |s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.close_overlays();
            }
        }))
}

/// The About sheet: the build's version and the one-sentence promise.
fn about_layer<S: Host>(t: &Theme) -> El {
    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(about_sheet::<S>(t))
}

fn about_sheet<S: Host>(t: &Theme) -> El {
    let content = col()
        .w_full()
        .gap(space::SM)
        .child(
            text(env!("CARGO_PKG_VERSION"))
                .nowrap()
                .font(t.mono(13.0, 500.0))
                .color(t.text_muted),
        )
        .child(
            text("Records and cleans up voice on this PC. Local by default: no account, no cloud.")
                .wrap()
                .font(t.ui(14.0, 400.0))
                .color(t.text),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .child(button_secondary(t, "Close", false).on_press(|s: &mut S| {
                    if let Some(state) = s.record_state_mut() {
                        state.close_overlays();
                    }
                })),
        );
    // `false`: the sheet's own X has no handler, so the typed `Close` below is the one control;
    // Esc and a press on the dim also close it.
    crate::components::sheet(t, "About Aura", 360.0, content, false).modal(true, |s: &mut S| {
        if let Some(state) = s.record_state_mut() {
            state.close_overlays();
        }
    })
}

/// A transparent cover that closes the input device picker on a press anywhere else.
fn device_menu_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.device_menu_open = false;
            }
        })
}

/// A transparent cover that closes the retake confirmation on a press anywhere else (Slice 8).
fn retake_scrim<S: Host>(t: &Theme) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(t.canvas.alpha(0.0))
        .on_background_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.retake_confirm_open = false;
            }
        })
}

/// The confirmed `Discard & retake`, anchored above its button (Slice 8): `Keep` leaves the
/// take alone, so a discarded take is always a second, deliberate press.
fn retake_popover<S: Host>(state: &State, t: &Theme) -> El {
    let name = state
        .take
        .as_ref()
        .map_or("this take", |take| take.name.as_str());
    let keep = button_secondary(t, "Keep", false).on_press(|s: &mut S| {
        if let Some(state) = s.record_state_mut() {
            state.retake_confirm_open = false;
        }
    });
    let body = col()
        .gap(space::XS + 2.0)
        .child(
            text("Discard this take?")
                .nowrap()
                .font(t.ui(14.0, 600.0))
                .color(t.text),
        )
        .child(
            text(format!(
                "Deletes {name} and starts a fresh recording immediately."
            ))
            .wrap()
            .font(t.ui(12.0, 400.0))
            .color(t.text_muted),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(space::SM)
                .child(keep)
                .child(discard_button::<S>(t)),
        );
    crate::components::popover(t, body).w(276.0).anchored(
        "record-retake",
        Side::Top,
        Align::End,
        6.0,
    )
}

/// The popover's confirming press: delete the take and start over (Slice 8).
fn discard_button<S: Host>(t: &Theme) -> El {
    el().h(32.0)
        .px(space::SM + 4.0)
        .center()
        .radius(radius::SM)
        .fill(t.error)
        .role("button")
        .label("Discard & retake")
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .hover_fill(t.error.alpha(0.9))
        .press_fill(t.error.alpha(0.8))
        .on_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.discard_and_retake();
            }
        })
        .child(
            text("Discard & retake")
                .nowrap()
                .font(t.ui(13.0, 500.0))
                .color(t.on_signal),
        )
}

/// Anchored WASAPI input device list (REC-01), with a check on the active device and `Refresh`.
fn device_menu_popover<S: Host>(state: &State, t: &Theme) -> El {
    let active_id = state.recorder.as_ref().and_then(Recorder::device_id);
    let mut list = col().w(324.0).gap(2.0);
    list = list.child(menu_label(t, "Input devices"));

    if let Some(error) = &state.device_list_error {
        list = list.child(
            row().w_full().px(space::SM).py(space::XS).child(
                text(error.clone())
                    .wrap()
                    .font(t.ui(12.0, 500.0))
                    .color(t.error),
            ),
        );
    } else if state.input_devices.is_empty() {
        list = list.child(menu_entry::<S>(
            t,
            Glyph::Mic,
            "No input devices found",
            "record-device-empty",
            false,
            |_, _| {},
        ));
    } else {
        for (index, device) in state.input_devices.iter().enumerate() {
            let active = active_id == Some(device.id.as_str());
            let device_id = device.id.clone();
            let key = format!("record-device-{index}");
            list = list.child(device_row::<S>(t, device, active, &key, move |s, _| {
                if let Some(state) = s.record_state_mut() {
                    state.select_input_device(device_id.clone());
                }
            }));
        }
    }

    list = list.child(menu_divider(t)).child(menu_entry::<S>(
        t,
        Glyph::Retry,
        "Refresh devices",
        "record-device-refresh",
        true,
        |s, _| {
            if let Some(state) = s.record_state_mut() {
                state.refresh_input_devices();
            }
        },
    ));

    crate::components::popover(t, list).w(340.0).anchored(
        "record-input-pill",
        Side::Bottom,
        Align::Center,
        6.0,
    )
}

/// One device row inside the input picker: status dot, name, optional sample rate and check.
fn device_row<S: Host>(
    t: &Theme,
    device: &InputDeviceInfo,
    active: bool,
    key: &str,
    action: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let dot_color = if active { t.ready } else { t.clear() };
    let mut body = row()
        .key(key)
        .h(36.0)
        .w_full()
        .px(space::SM)
        .gap(space::SM)
        .center_y()
        .radius(radius::SM)
        .fill(if active {
            t.surface_subtle
        } else {
            t.surface.alpha(0.0)
        })
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .role("button")
        .label(if active {
            format!("{} (active)", device.name)
        } else {
            device.name.clone()
        })
        .child(el().size(6.0, 6.0).radius(radius::FULL).fill(dot_color))
        .child(
            text(device.name.clone())
                .grow(1.0)
                .min_w(0.0)
                .nowrap()
                .truncate()
                .font(t.ui(14.0, 500.0))
                .color(t.text),
        );

    if active {
        body = body.child(icon(Glyph::Check, t.ready));
    } else if let Some(rate) = device.default_sample_rate {
        body = body.child(
            text(format_khz(rate))
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        );
    }

    body.on_press_tx(action)
}

fn input_pill<S: Host>(t: &Theme, state: &State) -> El {
    let recording = state.is_recording();
    let (dot, label) = match &state.recorder {
        Some(_) if recording => (t.signal, state.device_name().to_owned()),
        Some(_) => (t.ready, state.device_name().to_owned()),
        None => (t.text_muted, state.device_name().to_owned()),
    };

    let border_width = if state.device_menu_open { 1.5 } else { 1.0 };
    let border_color = if state.device_menu_open {
        t.text
    } else {
        t.hairline
    };

    let mut pill = row()
        .key("record-input-pill")
        .h(40.0)
        .px(space::MD)
        .gap(space::SM)
        .items_center()
        .radius(radius::MD)
        .fill(t.surface)
        .border(border_width, border_color)
        .role("button")
        .label(format!("Input: {label}"))
        .child(el().size(8.0, 8.0).radius(radius::FULL).fill(dot))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));

    if let Some(recorder) = &state.recorder {
        pill = pill
            .child(
                text("·")
                    .nowrap()
                    .font(t.mono(12.0, 500.0))
                    .color(t.text_muted),
            )
            .child(
                text(format!("MONO · {}", format_khz(recorder.sample_rate())))
                    .nowrap()
                    .font(t.mono(12.0, 500.0))
                    .color(t.text_muted),
            );
    }

    pill = pill.child(icon(Glyph::ChevronDown, t.text_muted));

    if recording {
        pill.disabled(true)
            .opacity(0.6)
            .help("Stop to change input")
    } else {
        pill.hover_fill(t.surface_subtle)
            .press_fill(t.neutral_90)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .help("Choose input device")
            .on_press(|s: &mut S| {
                if let Some(state) = s.record_state_mut() {
                    state.toggle_device_menu();
                }
            })
    }
}

fn level_meter<S: Host>(t: &Theme, state: &State) -> El {
    let mut meter = row()
        .items_center()
        .gap(space::MD)
        .child(
            text("INPUT")
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        )
        .child(segmented_meter_bar(
            t,
            state.level.peak,
            state.peak_hold,
            METER_WIDTH,
            8.0,
        ))
        .child(
            text(format_level_db(state.level.peak))
                .nowrap()
                .w(64.0)
                .align(Align::End)
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        );
    if state.clipped {
        meter = meter.child(clip_badge::<S>(t));
    }
    meter
}

/// The clickable `CLIP` latch beside a level readout (Slice 8): one press clears it.
fn clip_badge<S: Host>(t: &Theme) -> El {
    el().key("record-clip-badge")
        .h(22.0)
        .px(space::XS + 3.0)
        .center()
        .radius(radius::SM)
        .fill(t.error)
        .role("button")
        .label("Clear clipping")
        .help("Clear the clip latch")
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .hover_fill(t.error.alpha(0.88))
        .press_fill(t.error.alpha(0.76))
        .on_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.clear_clip();
            }
        })
        .child(
            text("CLIP")
                .nowrap()
                .font(t.mono(10.0, 700.0))
                .color(t.on_signal),
        )
}

/// The segmented green / amber (`−12 dB`) / red (`−3 dB`) meter bar with a peak-hold tick,
/// shared by Record's input meters and Edit's `OUT` meter (Slice 8).
///
/// The zone edges are the real dB thresholds mapped through [`meter_fraction`]'s
/// perceptual `sqrt` curve, so amber really starts at `−12 dB` and red at `−3 dB`.
pub(crate) fn segmented_meter_bar(
    t: &Theme,
    peak: f32,
    peak_hold: f32,
    width: f32,
    height: f32,
) -> El {
    let filled = (meter_fraction(peak) * width).clamp(0.0, width);
    let green_end = meter_green_end() * width;
    let red_start = meter_red_start() * width;
    let zones = [
        (0.0, green_end, t.ready),
        (green_end, red_start, t.warning),
        (red_start, width, t.error),
    ];

    let mut bar = el()
        .size(width, height)
        .radius(radius::FULL)
        .fill(t.hairline)
        .clip_rounded(radius::FULL);
    for (start, end, color) in zones {
        let segment = (end.min(filled) - start).max(0.0);
        if segment > 0.0 {
            bar = bar.child(el().size(segment, height).absolute(start, 0.0).fill(color));
        }
    }
    if peak_hold > 0.001 {
        let x = meter_fraction(peak_hold) * (width - 2.0);
        bar = bar.child(el().size(2.0, height).absolute(x, 0.0).fill(t.text));
    }
    bar
}

/// Active recording / paused body (REC-06): compact header strip, scrolling vermilion
/// waveform with ruler and 70%-anchored head, Pause/Resume + Stop controls.
fn live_recording_body<S: Host>(t: &Theme, state: &State, take: &Take, cx: &Cx<S>) -> El {
    let fallback_width = (cx.window_size().0 - 2.0 * space::LG - 2.0).max(320.0);
    let (lane_width, lane_height) = cx
        .layout_size("record-waveform")
        .map_or((fallback_width, LIVE_WAVE_FALLBACK_HEIGHT), |[w, h]| {
            (w.max(1.0), h.max(1.0))
        });

    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(space::MD)
        .child(input_pill::<S>(t, state))
        .child(
            text(format_timecode(state.display_seconds()))
                .nowrap()
                .font(t.mono(42.0, 500.0))
                .color(t.text),
        )
        .child(compact_level_meter::<S>(t, state));

    let controls = row()
        .w_full()
        .items_center()
        .justify_center()
        .gap(space::LG)
        .flex_wrap()
        .child(pause_button::<S>(t, state.is_paused()))
        .child(record_button::<S>(t, state))
        .child(marker_button::<S>(t, take.markers.len()))
        .child(retake_button::<S>(t));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .padding(space::LG)
        .gap(space::MD)
        .items_center()
        .child(header)
        .child(live_waveform_card(
            t,
            take,
            state.is_paused(),
            lane_width,
            lane_height,
        ))
        .child(controls);

    if matches!(state.status, Status::Recording) && state.input_lost_since.is_some() {
        body = body.child(warning_banner(t, INPUT_LOST));
    }
    body
}

/// Compact input meter in the active-recording header strip.
fn compact_level_meter<S: Host>(t: &Theme, state: &State) -> El {
    let mut meter = row()
        .items_center()
        .gap(space::SM)
        .child(
            text("INPUT")
                .nowrap()
                .font(t.mono(11.0, 500.0))
                .color(t.text_muted),
        )
        .child(segmented_meter_bar(
            t,
            state.level.peak,
            state.peak_hold,
            136.0,
            8.0,
        ))
        .child(
            text(format_level_db(state.level.peak))
                .nowrap()
                .w(56.0)
                .align(Align::End)
                .font(t.mono(12.0, 500.0))
                .color(t.text_muted),
        );
    if state.clipped {
        meter = meter.child(clip_badge::<S>(t));
    }
    meter
}

/// Pause / Resume (`P`) button beside the Stop square during an active take.
fn pause_button<S: Host>(t: &Theme, paused: bool) -> El {
    let (glyph, label, help) = if paused {
        (Glyph::Play, "Resume", "Resume recording")
    } else {
        (Glyph::Pause, "Pause", "Pause recording")
    };
    button_with_icon(t, glyph, label, false)
        .key("record-pause")
        .w(120.0)
        .px(space::MD)
        .justify_center()
        .help(help)
        .help_keys(["P"])
        .on_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.toggle_pause();
            }
        })
}

/// Drop-marker (`B`) button beside the Stop square during an active take.
fn marker_button<S: Host>(t: &Theme, count: usize) -> El {
    let label = if count == 0 {
        "Marker".to_owned()
    } else {
        format!("Marker ({count})")
    };
    button_with_icon(t, Glyph::Marker, &label, false)
        .key("record-marker")
        .w(120.0)
        .px(space::MD)
        .justify_center()
        .help("Drop marker at playhead")
        .help_keys(["B"])
        .on_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.drop_marker();
            }
        })
}

/// The confirmed `Discard & retake` control beside Stop (Slice 8): it only opens the
/// confirmation, so a press never deletes a take on its own.
fn retake_button<S: Host>(t: &Theme) -> El {
    row()
        .key("record-retake")
        .h(36.0)
        .px(space::SM + 4.0)
        .gap(space::XS + 2.0)
        .center_y()
        .radius(radius::SM)
        .fill(t.error_tint)
        .border(1.0, t.error.alpha(0.28))
        .role("button")
        .label("Discard & retake")
        .help("Delete this take and start a fresh one")
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .hover_fill(t.error_tint)
        .press_fill(t.error_tint)
        .on_press(|s: &mut S| {
            if let Some(state) = s.record_state_mut() {
                state.retake_confirm_open = true;
            }
        })
        .child(
            text("↺ Discard & retake")
                .nowrap()
                .font(t.ui(13.0, 500.0))
                .color(t.error),
        )
}

/// Scrolling live waveform card (REC-06): shares the exact ruler and continuous 1-px solid
/// waveform renderer used by the Edit pane, drawn in vermilion while recording and ink while
/// paused.
fn live_waveform_card(t: &Theme, take: &Take, paused: bool, width: f32, height: f32) -> El {
    let recorded_secs = take.live_peaks.duration_secs();
    let (win_start, win_end) = live_window_bounds(recorded_secs, width);
    let view = edit::View {
        start_secs: win_start,
        end_secs: win_end,
    };

    let ruler = edit::ruler_ticks_el(t, view, width)
        .fill(t.canvas)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.hairline);

    let wave_color = if paused { t.waveform } else { t.signal };
    let shape = live_waveform_shape(
        &take.live_peaks,
        &take.pause_seams,
        &take.markers,
        view,
        width,
        height,
        wave_color,
        t.hairline,
        t.text_muted,
        t.signal,
        t.warning,
    );

    col()
        .w_full()
        .grow(1.0)
        .min_h(220.0)
        .radius(radius::MD)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .clip_rounded(radius::MD)
        .child(ruler)
        .child(
            el().w_full()
                .grow(1.0)
                .child(canvas(shape).key("record-waveform").w_full().h_full()),
        )
}

/// Visible `[start_secs, end_secs]` window for the live waveform at `width` pt.
/// Scrolls once the head crosses 70% of the canvas (REC-06).
fn live_window_bounds(recorded_secs: f64, width: f32) -> (f64, f64) {
    let span = (f64::from(width.max(320.0)) / LIVE_WAVE_PX_PER_SEC).max(8.0);
    let anchor = span * LIVE_WAVE_HEAD_FRACTION;
    if recorded_secs > anchor {
        let start = recorded_secs - anchor;
        (start, start + span)
    } else {
        (0.0, span)
    }
}

#[allow(clippy::too_many_arguments)]
fn live_waveform_shape(
    peaks: &LivePeaks,
    pause_seams: &[usize],
    markers: &[aura_doc::Marker],
    view: edit::View,
    width: f32,
    height: f32,
    wave_color: Color,
    zero_color: Color,
    seam_color: Color,
    head_color: Color,
    marker_color: Color,
) -> Shape {
    let mut shape = edit::waveform_shape_for_view(
        peaks.sample_rate(),
        peaks.frames(),
        view,
        width,
        height,
        wave_color,
        zero_color,
        |start, end, columns| peaks.columns(start, end, columns),
    );

    let sr = f64::from(peaks.sample_rate().max(1));
    // Subtle vertical hairlines where the take was paused and resumed.
    for &seam_frame in pause_seams {
        let seam_secs = seam_frame as f64 / sr;
        if seam_secs >= view.start_secs && seam_secs <= view.end_secs {
            let x = view.time_to_x(seam_secs, width);
            shape = shape.rect([x, 0.0, 1.0, height], seam_color.alpha(0.55));
        }
    }

    // Marker hairlines and top-edge flag pins dropped during the take.
    for marker in markers {
        let marker_secs = marker.frame as f64 / sr;
        if marker_secs >= view.start_secs && marker_secs <= view.end_secs {
            let x = view.time_to_x(marker_secs, width);
            shape = shape.rect([x, 0.0, 1.0, height], marker_color.alpha(0.75));
            shape = shape.fill(vec![[x, 0.0], [x + 8.0, 4.0], [x, 8.0]], marker_color);
        }
    }

    // Live head vertical line.
    let head_x = view
        .time_to_x(peaks.duration_secs(), width)
        .clamp(0.0, (width - 2.0).max(0.0));
    shape = shape.rect([head_x, 0.0, 2.0, height], head_color);
    shape
}

fn record_button<S: Host>(t: &Theme, state: &State) -> El {
    let active = state.is_recording();
    // A take already running (or paused) can always be stopped, even after its input vanished.
    // Otherwise the button is live only while the device is running (REC-05).
    let live = active || state.recorder.as_ref().is_some_and(Recorder::is_running);
    let (size, shape, glyph) = if active {
        // REC-06: the round record button becomes a 72 pt stop square.
        (72.0, radius::MD, icon_at(Glyph::Stop, t.record_glyph, 2.0))
    } else {
        (
            80.0,
            radius::FULL,
            icon_at(Glyph::Record, t.record_glyph, 1.75),
        )
    };

    let mut button = el()
        .size(size, size)
        .radius(shape)
        .center()
        .fill(t.signal)
        .role("button")
        .label(if active { "Stop" } else { "Record" })
        .child(glyph);

    if live {
        button = button
            .hover_fill(t.signal_hover)
            .press_fill(t.signal_hover)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .help(if active {
                "Stop recording"
            } else {
                "Start recording"
            })
            .help_keys(["Space"])
            .on_press(|s: &mut S| {
                if let Some(state) = s.record_state_mut() {
                    state.toggle();
                }
            });
    } else {
        // REC-05: 40% with "No input found".
        button = button
            .opacity(0.4)
            .disabled(true)
            .focusable(false)
            .help("No input found");
    }
    button
}

fn status_area<S: Host>(t: &Theme, state: &State) -> El {
    let mut column = col().items_center().gap(space::SM);
    if let Some(message) = &state.notice {
        column = column.child(notice_row(t, message));
    }

    // REC-09: an input that vanished mid-take is a warning, not a save failure.
    if matches!(state.status, Status::Recording) && state.input_lost_since.is_some() {
        return column.child(warning_banner(t, INPUT_LOST));
    }

    // REC-05: with no input the status reads "No input found"; the real opening error still
    // gets its own inline row underneath.
    if state.recorder.is_none() {
        column = column.child(status_line(t, t.text_muted, "No input found"));
        if let Status::Failed(message) = &state.status {
            column = column.child(error_row::<S>(t, message));
        }
        return column;
    }

    column.child(match &state.status {
        Status::Failed(message) => error_row::<S>(t, message),
        Status::Recording => status_line(t, t.signal, "Recording"),
        Status::Paused => status_line(t, t.warning, "Paused"),
        Status::Saved { seconds, file, .. } => status_line(
            t,
            t.ready,
            &format!("Saved {} · {file}", format_saved_time(*seconds)),
        ),
        Status::Idle => status_line(t, t.text_muted, "Ready"),
    })
}

/// A launch notice: a corrupt or missing-source project left the app on Record (MOD-04).
fn notice_row(t: &Theme, message: &str) -> El {
    row()
        .w(720.0)
        .padding(space::SM + 4.0)
        .gap(space::SM)
        .items_center()
        .radius(radius::MD)
        .fill(t.warning_tint)
        .border(1.0, t.warning)
        .role("status")
        .label(message)
        .child(el().size(6.0, 6.0).radius(radius::FULL).fill(t.warning))
        .child(
            text(message)
                .wrap()
                .grow(1.0)
                .font(t.ui(14.0, 400.0))
                .color(t.warning),
        )
}

fn status_line(t: &Theme, dot: Color, label: &str) -> El {
    row()
        .h(24.0)
        .gap(space::SM)
        .items_center()
        .role("status")
        .label(label)
        .child(el().size(6.0, 6.0).radius(radius::FULL).fill(dot))
        .child(
            text(label)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.text_muted),
        )
}

fn warning_banner(t: &Theme, label: &str) -> El {
    row()
        .padding(space::SM + 4.0)
        .gap(space::SM)
        .items_center()
        .radius(radius::MD)
        .fill(t.warning_tint)
        .border(1.0, t.warning)
        .role("status")
        .label(label)
        .child(el().size(6.0, 6.0).radius(radius::FULL).fill(t.warning))
        .child(
            text(label)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.warning),
        )
}

fn error_row<S: Host>(t: &Theme, message: &str) -> El {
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
        )
        .child(
            button_with_icon(t, Glyph::Retry, "Try again", false).on_press(|s: &mut S| {
                if let Some(state) = s.record_state_mut() {
                    state.retry();
                }
            }),
        )
}

// --- Pure helpers (unit tested without a device) -------------------------------------------

/// The saved-status time: `M:SS.d`, as in `Saved 0:02.0 · take-0001.wav`.
fn format_saved_time(seconds: f64) -> String {
    let tenths = seconds_to_tenths(seconds);
    let minutes = tenths / 600;
    let secs = (tenths / 10) % 60;
    let tenth = tenths % 10;
    format!("{minutes}:{secs:02}.{tenth}")
}

/// Seconds from the device frame delta. A zero rate has no duration.
#[cfg(test)]
fn elapsed_seconds(captured: u64, start: u64, sample_rate: u32) -> f64 {
    if sample_rate == 0 {
        return 0.0;
    }
    captured.saturating_sub(start) as f64 / f64::from(sample_rate)
}

/// The saved length: frames that actually reached the file, at the negotiated rate.
fn written_seconds(frames: usize, sample_rate: u32) -> f64 {
    if sample_rate == 0 {
        return 0.0;
    }
    frames as f64 / f64::from(sample_rate)
}

/// REC-11: a take under half a second (including no frames at all) is discarded.
fn is_short_take(frames: usize, sample_rate: u32) -> bool {
    written_seconds(frames, sample_rate) < MIN_TAKE_SECONDS
}

/// REC-09: whether the lost-input grace window has elapsed.
fn input_loss_expired(since: f64, now: f64) -> bool {
    now - since >= INPUT_LOSS_GRACE
}

/// The meter is drawn from `sqrt(peak)` so quiet speech still moves visibly.
fn meter_fraction(peak: f32) -> f32 {
    if !peak.is_finite() {
        return 0.0;
    }
    peak.clamp(0.0, 1.0).sqrt()
}

/// The linear amplitude of `db` decibels relative to full scale.
fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

/// Where the meter's green zone ends on the bar's curve (Slice 8: `−12 dB`).
fn meter_green_end() -> f32 {
    meter_fraction(db_to_linear(METER_GREEN_END_DB))
}

/// Where the meter's red zone starts on the bar's curve (Slice 8: `−3 dB`).
fn meter_red_start() -> f32 {
    meter_fraction(db_to_linear(METER_RED_START_DB))
}

/// Peak in dBFS, with the design's minus sign, or `-∞ dB` for silence.
fn format_level_db(peak: f32) -> String {
    if !peak.is_finite() || peak <= 1e-6 {
        return "-∞ dB".to_owned();
    }
    let db = 20.0 * peak.log10();
    format!("{db:.0} dB").replace('-', "-")
}

/// `take-0001.wav`.
fn take_file_name(number: u32) -> String {
    format!("take-{number:04}.wav")
}

/// The next free number: one past the highest existing take.
fn next_take_number(numbers: impl IntoIterator<Item = u32>) -> u32 {
    numbers
        .into_iter()
        .max()
        .map_or(1, |number| number.saturating_add(1).max(1))
}

/// The number in a canonical take file name.
fn take_number(name: &str) -> Option<u32> {
    name.strip_prefix("take-")?
        .strip_suffix(".wav")?
        .parse()
        .ok()
}

/// Existing take numbers in `dir`, ignoring anything unreadable.
fn existing_take_numbers(dir: &Path) -> Vec<u32> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().and_then(take_number))
        .collect()
}

/// Where takes are written: `Documents\Aura Recordings` (MOD-01).
///
/// `AURA_RECORDINGS_DIR` overrides the folder for tests and automated runs, so they never write
/// into a person's Documents. Without a home directory, fall back to the process directory.
pub(crate) fn recordings_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AURA_RECORDINGS_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        return PathBuf::from(home)
            .join("Documents")
            .join("Aura Recordings");
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("Aura Recordings")
}

/// Settings file that persists the chosen input device ID (REC-01).
fn input_device_file() -> PathBuf {
    aura_ai::config::settings_dir().join(INPUT_DEVICE_FILE_NAME)
}

/// Read the saved input device ID from `path`, ignoring missing or blank files.
fn load_saved_device_from(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Write `device_id` to `path`, creating parent folders as needed.
fn save_device_to(path: &Path, device_id: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, device_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Record screen with no device open, so a test never takes the microphone.
    fn unrecorded() -> State {
        State {
            dark: Some(false),
            recorder: None,
            selected_device_id: None,
            take: None,
            status: Status::Idle,
            notice: None,
            level: Level::default(),
            peak_hold: 0.0,
            peak_hold_until: 0.0,
            clipped: false,
            retake_confirm_open: false,
            input_lost_since: None,
            device_menu_open: false,
            input_devices: Vec::new(),
            device_list_error: None,
            menu_open: false,
            recent: Vec::new(),
            about_open: false,
            shortcuts_open: false,
        }
    }

    #[test]
    fn open_menu_shows_the_overflow_and_loads_at_most_five_recents() {
        let mut state = unrecorded();
        state.open_menu();
        assert!(state.menu_open, "the overflow is up");
        assert!(
            state.recent.len() <= 5,
            "the Recent section holds at most five projects, found {}",
            state.recent.len()
        );

        // IMP-05: a row names the project and the folder it lives in.
        let entry = library::RecentEntry {
            project_file: PathBuf::from(r"C:\Users\ada\Documents\Aura Recordings\take-0001.aura"),
            name: "take-0001".to_owned(),
            origin: None,
        };
        assert_eq!(
            recent_folder(&entry).as_deref(),
            Some(r"C:\Users\ada\Documents\Aura Recordings"),
            "the row's second line is the project's folder"
        );
        assert_eq!(
            recent_label(&entry),
            r"take-0001 — C:\Users\ada\Documents\Aura Recordings",
            "the accessible label names both"
        );
    }

    #[test]
    fn close_overlays_clears_the_menu_the_map_and_about() {
        let mut state = unrecorded();
        state.menu_open = true;
        state.shortcuts_open = true;
        state.about_open = true;
        state.close_overlays();
        assert!(!state.menu_open, "the menu closes");
        assert!(!state.shortcuts_open, "the keyboard map closes");
        assert!(!state.about_open, "About closes");
    }

    #[test]
    fn an_idle_screen_is_not_recording() {
        let mut state = unrecorded();
        assert!(!state.is_recording(), "idle is not recording");
        state.status = Status::Recording;
        assert!(state.is_recording(), "a live take reports recording");
    }

    #[test]
    fn escape_closes_the_overflow_first() {
        let mut state = unrecorded();
        state.open_menu();
        let mut tx = Tx::default();
        assert!(
            on_key(
                &mut state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default(),
                },
                &mut tx
            ),
            "Esc is the menu's"
        );
        assert!(!state.menu_open, "the menu closes");
        assert!(
            !on_key(
                &mut state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default(),
                },
                &mut tx
            ),
            "with nothing open, an idle screen lets Esc through"
        );
    }

    #[test]
    fn saved_time_is_minutes_and_tenths() {
        assert_eq!(format_saved_time(2.0), "0:02.0");
        assert_eq!(format_saved_time(125.4), "2:05.4");
    }

    #[test]
    fn elapsed_comes_from_captured_frames() {
        assert_eq!(elapsed_seconds(96_000, 0, 48_000), 2.0);
        assert_eq!(
            elapsed_seconds(1_000, 500, 44_100),
            500.0 / 44_100.0,
            "the delta, not the absolute count"
        );
        assert_eq!(
            elapsed_seconds(10, 20, 48_000),
            0.0,
            "a stale count is clamped"
        );
        assert_eq!(
            elapsed_seconds(10, 0, 0),
            0.0,
            "a zero rate has no duration"
        );
    }

    #[test]
    fn take_names_pad_to_four_digits_and_stay_monotonic() {
        assert_eq!(take_file_name(1), "take-0001.wav");
        assert_eq!(take_file_name(12), "take-0012.wav");
        assert_eq!(take_file_name(9_999), "take-9999.wav");
        assert_eq!(take_file_name(10_000), "take-10000.wav");
        assert_eq!(next_take_number(Vec::<u32>::new()), 1);
        assert_eq!(next_take_number([1, 2, 3]), 4);
        assert_eq!(next_take_number([7, 2]), 8);
        assert_eq!(next_take_number([9_999]), 10_000);
    }

    #[test]
    fn take_number_parses_only_canonical_names() {
        assert_eq!(take_number("take-0012.wav"), Some(12));
        assert_eq!(take_number("take-12.wav"), Some(12));
        assert_eq!(take_number("take-10000.wav"), Some(10_000));
        assert_eq!(take_number("take-x.wav"), None);
        assert_eq!(take_number("other-0001.wav"), None);
        assert_eq!(take_number("take-0001.aura"), None);
    }

    #[test]
    fn saved_seconds_come_from_written_frames() {
        assert_eq!(written_seconds(96_000, 48_000), 2.0);
        assert_eq!(written_seconds(24_000, 48_000), 0.5);
        assert_eq!(written_seconds(10, 0), 0.0);
    }

    #[test]
    fn a_take_under_half_a_second_is_short() {
        assert!(is_short_take(0, 48_000));
        assert!(is_short_take(23_999, 48_000), "0.499 s is short");
        assert!(!is_short_take(24_000, 48_000), "0.5 s is kept");
        assert!(!is_short_take(96_000, 48_000));
    }

    #[test]
    fn a_lost_input_waits_five_seconds_before_stopping() {
        assert!(!input_loss_expired(10.0, 10.0));
        assert!(!input_loss_expired(10.0, 14.999));
        assert!(input_loss_expired(10.0, 15.0));
    }

    #[test]
    fn meter_fraction_is_clamped_and_never_nan() {
        assert_eq!(meter_fraction(0.0), 0.0);
        assert_eq!(meter_fraction(1.0), 1.0);
        assert_eq!(meter_fraction(2.0), 1.0);
        assert_eq!(meter_fraction(-1.0), 0.0);
        assert_eq!(meter_fraction(f32::NAN), 0.0);
    }

    #[test]
    fn level_db_reads_silence_quiet_and_full_scale() {
        assert_eq!(format_level_db(0.0), "-∞ dB");
        assert_eq!(format_level_db(0.5), "-6 dB");
        assert_eq!(format_level_db(1.0), "0 dB");
    }

    #[test]
    fn device_menu_is_blocked_while_recording_and_closes_on_escape() {
        let mut state = unrecorded();
        state.status = Status::Recording;
        state.toggle_device_menu();
        assert!(
            !state.device_menu_open,
            "REC-01: device picker cannot open while recording"
        );

        state.status = Status::Idle;
        state.toggle_device_menu();
        assert!(state.device_menu_open, "device picker opens while idle");

        let mut tx = Tx::default();
        assert!(
            on_key(
                &mut state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default(),
                },
                &mut tx
            ),
            "Esc closes the open device picker"
        );
        assert!(!state.device_menu_open);
    }

    #[test]
    fn saved_input_device_round_trips_and_ignores_blank_or_missing_files() {
        let dir = std::env::temp_dir().join(format!("aura-ui-input-dev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join(INPUT_DEVICE_FILE_NAME);

        assert_eq!(load_saved_device_from(&file), None, "missing file is None");
        save_device_to(&file, "wasapi:mic-123").expect("save device id");
        assert_eq!(
            load_saved_device_from(&file).as_deref(),
            Some("wasapi:mic-123")
        );
        fs::write(&file, "   \n").expect("write blank");
        assert_eq!(load_saved_device_from(&file), None, "blank file is None");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_and_resume_toggle_with_p_and_keep_take_active() {
        let mut state = unrecorded();
        let mut tx = Tx::default();
        // Idle screen ignores P.
        assert!(!on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("p".into()),
                mods: Default::default(),
            },
            &mut tx
        ));

        state.status = Status::Recording;
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("p".into()),
                mods: Default::default(),
            },
            &mut tx
        ));
        assert!(state.is_paused(), "P pauses an active recording");
        assert!(state.is_recording(), "paused take still counts as active");

        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("P".into()),
                mods: Default::default(),
            },
            &mut tx
        ));
        assert!(!state.is_paused(), "second P resumes recording");
        assert!(matches!(state.status, Status::Recording));
    }

    #[test]
    fn live_window_scrolls_after_head_passes_seventy_percent() {
        // 1200 pt at 120 pt/s = 10 s visible window; 70% anchor = 7 s.
        let (start, end) = live_window_bounds(3.0, 1200.0);
        assert_eq!(start, 0.0);
        assert!((end - 10.0).abs() < 1e-6);

        let (start, end) = live_window_bounds(12.0, 1200.0);
        assert!(
            (start - 5.0).abs() < 1e-6,
            "head pinned at 70% (7 s into window)"
        );
        assert!((end - 15.0).abs() < 1e-6);
    }

    #[test]
    fn live_waveform_matches_edit_waveform_geometry() {
        let samples: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.03).sin() * 0.7).collect();
        let batch = aura_wave::Peaks::build(&samples, 48_000);
        let mut live = LivePeaks::new(48_000);
        for chunk in samples.chunks(512) {
            live.push(chunk);
        }

        let view = edit::View {
            start_secs: 0.0,
            end_secs: 2.0,
        };
        let edit_rects = edit::waveform_rects_view(&batch, view, 600.0, 240.0);
        let live_rects = edit::waveform_rects_for_view(
            live.sample_rate(),
            live.frames(),
            view,
            600.0,
            240.0,
            |start, end, columns| live.columns(start, end, columns),
        );
        assert_eq!(live_rects, edit_rects);
    }

    #[test]
    fn b_drops_a_marker_during_recording_and_hands_off_on_stop() {
        let dir = std::env::temp_dir().join(format!("aura-ui-rec-marker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take-0001.wav");

        let mut writer = WavWriter::create(&path, 8_000, 1, WavFormat::Pcm16).unwrap();
        writer.write(&vec![0.2; 4_000]).unwrap();

        let mut state = unrecorded();
        state.take = Some(Take {
            writer,
            path: path.clone(),
            name: "take-0001.wav".into(),
            sample_rate: 8_000,
            live_peaks: LivePeaks::new(8_000),
            pause_seams: Vec::new(),
            markers: Vec::new(),
        });
        state.status = Status::Recording;

        let mut tx = Tx::default();
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Text("b".into()),
                mods: Default::default(),
            },
            &mut tx
        ));
        state
            .take
            .as_mut()
            .unwrap()
            .writer
            .write(&vec![0.2; 4_000])
            .unwrap();
        state.drop_marker();
        state.stop();

        assert_eq!(state.saved_take(), Some(path.as_path()));
        let markers = state.saved_take_markers();
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].frame, 4_000);
        assert_eq!(markers[0].label, "Marker 1");
        assert_eq!(markers[1].frame, 8_000);
        assert_eq!(markers[1].label, "Marker 2");

        // Handing off via Opening::begin_take_with_markers installs them on Edit.
        let mut opening = edit::Opening::begin_take_with_markers(&path, markers, true);
        let edit_state = opening.settle().expect("take settles").expect("take opens");
        assert_eq!(edit_state.markers().len(), 2);
        assert_eq!(edit_state.markers()[0].frame, 4_000);
        assert_eq!(edit_state.markers()[1].frame, 8_000);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A state with an open take writing a real WAV into `dir`, as `start` leaves it.
    fn state_with_take(dir: &Path, sample_rate: u32) -> (State, PathBuf) {
        let path = dir.join("take-0001.wav");
        let mut writer = WavWriter::create(&path, sample_rate, 1, WavFormat::Pcm16).unwrap();
        writer.write(&vec![0.9; 4_000]).unwrap();
        let mut state = unrecorded();
        state.take = Some(Take {
            writer,
            path: path.clone(),
            name: "take-0001.wav".into(),
            sample_rate,
            live_peaks: LivePeaks::new(sample_rate),
            pause_seams: Vec::new(),
            markers: Vec::new(),
        });
        state.status = Status::Recording;
        (state, path)
    }

    #[test]
    fn meter_zones_split_at_minus_twelve_and_minus_three_db() {
        let green_end = meter_green_end();
        let red_start = meter_red_start();
        assert!(
            (green_end - 0.501).abs() < 0.002,
            "the green zone ends at -12 dB, got {green_end}"
        );
        assert!(
            (red_start - 0.841).abs() < 0.002,
            "the red zone starts at -3 dB, got {red_start}"
        );
        assert!(green_end < red_start, "the three zones cannot overlap");
    }

    #[test]
    fn clip_badge_clears_on_reset_and_trips_at_unity() {
        let mut state = unrecorded();

        state.level = Level {
            peak: 0.99,
            rms: 0.4,
        };
        state.update_meter(0.0);
        assert!(!state.clipped, "a peak below full scale does not latch");
        assert!(
            (state.peak_hold - 0.99).abs() < 1e-6,
            "the hold keeps the loudest read, got {}",
            state.peak_hold
        );

        state.level = Level {
            peak: 1.0,
            rms: 0.5,
        };
        state.update_meter(1.0);
        assert!(state.clipped, "unity trips the clip badge");
        assert!((state.peak_hold - 1.0).abs() < 1e-6);

        state.level = Level {
            peak: 0.1,
            rms: 0.05,
        };
        state.update_meter(1.0 + PEAK_HOLD_SECS + 0.1);
        assert!(
            state.peak_hold < 1.0,
            "the hold decays once its 1.2 s window passes, got {}",
            state.peak_hold
        );

        state.clear_clip();
        assert!(!state.clipped, "the badge clears");
        assert_eq!(state.peak_hold, 0.0, "and so does the peak hold");
    }

    #[test]
    fn discard_and_retake_removes_partial_wav_and_resets_state() {
        let dir = std::env::temp_dir().join(format!("aura-ui-rec-retake-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (mut state, path) = state_with_take(&dir, 8_000);
        state.level = Level {
            peak: 1.0,
            rms: 0.5,
        };
        state.update_meter(0.0);
        state.retake_confirm_open = true;
        assert!(state.clipped, "the take latched a clip first");
        assert!(path.exists(), "the partial WAV exists before the discard");

        state.discard_and_retake();

        assert!(!path.exists(), "the partial WAV is deleted");
        assert!(state.take.is_none(), "the take is gone");
        assert!(
            matches!(state.status, Status::Idle),
            "the screen returns to Idle"
        );
        assert!(
            state.recorder.is_none(),
            "with no input there is nothing to start"
        );
        assert!(!state.clipped, "the clip latch is cleared");
        assert_eq!(state.peak_hold, 0.0, "and so is the peak hold");
        assert!(!state.retake_confirm_open, "the confirmation is closed");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_dismisses_the_retake_confirm_and_keeps_the_take() {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-rec-retake-esc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (mut state, path) = state_with_take(&dir, 8_000);
        state.retake_confirm_open = true;
        let mut tx = Tx::default();
        assert!(
            on_key(
                &mut state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default(),
                },
                &mut tx
            ),
            "Esc is the confirmation's"
        );
        assert!(!state.retake_confirm_open, "the confirmation closes");
        assert!(state.take.is_some(), "the take is kept (D-04)");
        assert!(path.exists(), "its file is still on disk");
        assert!(
            matches!(state.status, Status::Recording),
            "recording continues"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

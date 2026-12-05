//! The Edit screen: one saved take, drawn read-only (EDT-01, EDT-02, EDT-04, EDT-07,
//! EDT-21/22, EDT-25).
//!
//! This slice opens a take, draws its peaks and a playhead, and runs the transport. It does not
//! select, zoom or edit yet: the toolbar actions are present but disabled, and there is no
//! selection, overview strip or track panel. The waveform is one [`rune::Shape`] canvas, not one
//! element per column.
//!
//! Playback does not open an output device. [`Player`] renders the project and the poll loop
//! pulls realtime-sized blocks from the cached render, so the playhead reads exactly the frames
//! the transport has advanced and a headless snapshot renders the same screen as a window.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aura_audio::{Output, Player};
use aura_doc::Project;
use aura_io::{Wav, read_wav};
use aura_wave::{Peaks, Timeline};
use rune::color::Color;
use rune::{Align, Cx, El, Key, KeyEvent, Shape, Tx, canvas, col, el, memo, row, text};

use crate::components::{ChipTone, button_secondary, button_with_icon, chip, title_bar};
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
    /// Set by `R`: the shell leaves Edit for a fresh Record screen (EDT-23).
    leave: bool,
}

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
            leave: false,
        };

        match read_wav(path) {
            Ok(wav) => {
                // Build the peaks from the loaded samples before the Wav moves into the
                // project, so no sample buffer is cloned.
                let peaks = Peaks::build(mono_samples(&wav).as_ref(), wav.sample_rate);
                state.sample_rate = wav.sample_rate;
                state.channels = wav.channels;
                state.duration_secs = wav.duration_secs();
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
        let frames = (elapsed * f64::from(*sample_rate)).round() as usize;
        if frames == 0 {
            return;
        }
        scratch.clear();
        scratch.resize(frames.saturating_mul(channels), 0.0);
        player.pull(scratch);
        if scratch.capacity() > 64 * 1024 {
            scratch.shrink_to(0);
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
    let elapsed = state.last_poll.map_or(0.0, |last| (now - last).max(0.0));
    state.last_poll = Some(now);
    if !state.is_playing() {
        return false;
    }

    state.advance(elapsed);
    tx.wake_after(POLL_INTERVAL);
    true
}

/// `Space` toggles playback (EDT-21); `R` asks the shell to return to Record (EDT-23).
pub fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.text_focused() {
        return false;
    }
    let bare = !event.mods.cmd
        && !event.mods.ctrl
        && !event.mods.alt
        && !event.mods.logo
        && !event.mods.shift;

    match &event.key {
        Key::Text(typed) if typed == " " && bare => {
            if !tx.key_repeat() {
                state.toggle();
            }
            true
        }
        Key::Text(typed)
            if typed.eq_ignore_ascii_case("r")
                && !event.mods.cmd
                && !event.mods.ctrl
                && !event.mods.alt
                && !event.mods.logo =>
        {
            if !tx.key_repeat() {
                state.leave = true;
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

    col()
        .w_full()
        .h_full()
        .fill(theme.canvas)
        .child(bar)
        .child(body)
}

/// The loaded screen: toolbar, timeline (ruler + waveform) and transport.
fn ready_body<S: Host>(state: &State, t: &Theme, cx: &mut Cx<S>) -> El {
    let (width, height) = cx
        .layout_size("waveform")
        .map_or((FALLBACK_WIDTH, FALLBACK_HEIGHT), |[w, h]| (w, h));
    let peaks = state.peaks().expect("ready body only draws a loaded take");
    let playhead = playhead_x(
        state.position_frames(),
        state.sample_rate,
        state.duration_secs,
        width,
    );

    // The waveform and ruler depend only on the take, the laid-out width and the theme. Memos
    // keep them from rebuilding every poll; only the playhead below changes per frame.
    let take_version = (
        width.to_bits(),
        height.to_bits(),
        t.dark,
        state.sample_rate,
        state.duration_secs.to_bits(),
        state.path.as_os_str(),
    );
    let wave = memo("waveform", take_version, || {
        canvas(waveform_shape(peaks, width, height, t.waveform, t.hairline))
            .w_full()
            .h_full()
    });
    let ruler = memo(
        "edit-ruler",
        (
            width.to_bits(),
            t.dark,
            state.duration_secs.to_bits(),
            state.path.as_os_str(),
        ),
        || ruler_strip(t, state.duration_secs, width),
    );
    let triangle = playhead_triangle_x(playhead, width);

    let lane = row()
        .w_full()
        .grow(1.0)
        .fill(t.surface)
        .child(wave)
        .child(el().w(1.0).h_full().absolute(playhead, 0.0).fill(t.signal))
        .child(
            el().size(11.0, 8.0)
                .absolute(triangle, 0.0)
                .shape(Shape::new().fill([[0.0, 0.0], [11.0, 0.0], [5.5, 8.0]], t.signal)),
        );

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

/// The docked toolbar: take name, format chip, the edit actions (disabled until a selection
/// exists, EDT-12/13/14) and the way back to Record (EDT-23). Disabled actions have no handler.
fn toolbar<S: Host>(state: &State, t: &Theme) -> El {
    row()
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
        .child(chip(t, ChipTone::Neutral, &state.monitor_label(), false))
        .child(el().grow(1.0))
        .child(
            button_with_icon(t, "✂", "Trim", true)
                .help("Select a range first")
                .help_keys(["T"]),
        )
        .child(
            button_with_icon(t, "◐", "Fade", true)
                .help("Select a range first")
                .help_keys(["F"]),
        )
        .child(
            button_with_icon(t, "≈", "Normalize", true)
                .help("Select a range first")
                .help_keys(["N"]),
        )
        .child(
            button_with_icon(t, "●", "Record", false)
                .help("Start a new recording — this take stays saved")
                .help_keys(["R"])
                .on_press(|s: &mut S| s.leave_edit()),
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
        .child(button_secondary(t, "Dismiss", false).on_press(|s: &mut S| {
            if let Some(state) = s.edit_state_mut() {
                state.clear_device_error();
            }
        }))
}

/// The ruler strip: a tick and `M:SS(.d)` label per step, spaced from the timeline width.
fn ruler_strip(t: &Theme, duration_secs: f64, width: f32) -> El {
    let mut rail = el().w_full().h(RULER_HEIGHT).fill(t.canvas);
    for tick in ruler_ticks(duration_secs, width) {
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

/// The bottom transport bar: play/pause, the mono timecode and the Fit zoom label.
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
        .child(
            row()
                .h(24.0)
                .px(space::SM + 2.0)
                .items_center()
                .radius(radius::FULL)
                .fill(t.surface_subtle)
                .child(
                    text("Fit")
                        .nowrap()
                        .font(t.mono(12.0, 500.0))
                        .color(t.text_muted),
                ),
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
    let step = ruler_step(duration_secs, width);
    let timeline = Timeline::new(duration_secs, width);
    let mut ticks = Vec::new();
    if !(duration_secs.is_finite() && duration_secs > 0.0) || !(width.is_finite() && width > 0.0) {
        ticks.push(Tick {
            secs: 0.0,
            x: 0.0,
            label: format_ruler(0.0, step),
        });
        return ticks;
    }

    let count = (duration_secs / step + 1e-9).floor() as usize;
    for index in 0..=count {
        let secs = index as f64 * step;
        if secs > duration_secs + 1e-9 {
            break;
        }
        ticks.push(Tick {
            secs,
            x: timeline.time_to_x(secs),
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
    if !(width.is_finite() && width > 0.0) || !(height.is_finite() && height > 0.0) {
        return Vec::new();
    }
    let columns = width.floor().max(1.0) as usize;
    let data = peaks.columns(0, peaks.frames(), columns);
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

fn waveform_shape(peaks: &Peaks, width: f32, height: f32, ink: Color, zero: Color) -> Shape {
    let mut shape = Shape::new();
    if height.is_finite() && height > 0.0 {
        shape = shape.rect([0.0, height * 0.5 - 0.5, width, 1.0], zero);
    }
    for rect in waveform_rects(peaks, width, height) {
        if rect[3] > 0.0 {
            shape = shape.rect(rect, ink);
        }
    }
    shape
}

/// The playhead's left edge in points: the transport position through the timeline, clamped so
/// the 1 px line stays inside `0..width - 1`.
pub fn playhead_x(position_frames: usize, sample_rate: u32, duration_secs: f64, width: f32) -> f32 {
    if !(width.is_finite() && width > 0.0) || sample_rate == 0 {
        return 0.0;
    }
    let secs = position_frames as f64 / f64::from(sample_rate);
    let x = Timeline::new(duration_secs, width).time_to_x(secs);
    x.clamp(0.0, (width - 1.0).max(0.0))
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
}

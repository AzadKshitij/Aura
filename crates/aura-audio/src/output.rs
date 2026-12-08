//! Real device playback for a [`Player`] (EDT-21, EDT-22).
//!
//! [`Output`] opens the default output device through `cpal` and drives a
//! [`Player`] from the device callback. The device-independent core
//! ([`Transport`](crate::Transport), [`Preview`](crate::Preview),
//! [`Player`](crate::Player)) stays unchanged and testable without a device.
//!
//! # Threading and the lock contract
//!
//! The [`Player`] is shared between the UI thread and the audio callback behind
//! a `Mutex` (a documented, accepted deviation from the lock-free queue in the
//! engineering doc). The two sides use it differently:
//!
//! - The **UI thread** takes the lock normally for one short transport mutation
//!   (`play`, `pause`, `toggle`, `seek`, `stop`), a position read, or a
//!   [`Output::sync`] render. It never blocks waiting on the audio thread.
//! - The **audio callback** only ever calls `try_lock`. If the UI holds the lock
//!   (`WouldBlock`), the callback writes silence for that buffer instead of
//!   blocking the audio thread: a rare, single-buffer dropout beats a priority
//!   inversion. A *poisoned* lock (a panic elsewhere) is recovered with
//!   `PoisonError::into_inner`, so a panic can never wedge playback forever.
//!
//! [`Player::pull`] (and the mapping around it) allocates nothing and does not
//! panic, so the callback is real-time safe.
//!
//! # Buffer size
//!
//! When the device's [`SupportedBufferSize`] range allows a 10 ms buffer, the
//! stream requests `BufferSize::Fixed`; otherwise it uses the device default.
//! The buffer actually negotiated is reported by [`Output::buffer_size`].
//!
//! # Sample rate
//!
//! When the output device offers the take's exact sample rate, audio plays
//! directly with zero resampling. When the device only supports other rates
//! (such as 44.1 kHz Bluetooth headphones or a 96 kHz DAC), [`Output`] picks
//! the closest writable sample rate and resamples the cached playback buffer
//! via [`aura_dsp::resample::resample_to`]. Frame positions (`seek_frames`,
//! `set_stop_at`, `position_frames`) stay in take frames so callers never need
//! to care about the device's native rate.
//!
//! # Monitor mute (EDT-17)
//!
//! [`Output::set_monitor_muted`] stores a gain (`0.0` muted, `1.0` otherwise) in
//! an [`AtomicU32`] that the device callback reads and applies to the samples it
//! writes. It is the monitor only: the transport keeps advancing, and the
//! rendered take, export and the saved project never see it. v1 switches the
//! gain instantly with no click-safe ramp, so muting during playback may pop.

use std::str::FromStr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use aura_doc::Project;
use aura_dsp::PLAYBACK_RATES;
use aura_dsp::resample::{resample_to, scaled_len};
use aura_dsp::time_scale_speech;
use aura_io::Wav;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, DeviceId, SampleFormat, SizedSample, StreamConfig, SupportedBufferSize};
use thiserror::Error;

use crate::player::Player;

/// Frames the callback keeps room for in one go. A larger device buffer is
/// processed in several chunks, so this is a safety ceiling, not a limit on
/// buffer length. It is allocated up front, never inside the callback.
const CALLBACK_FRAMES: usize = 16_384;

/// Target buffer length: 10 ms, the engineering doc's shared-mode figure.
const TARGET_BUFFER_MS: u32 = 10;

/// The monitor gain a callback applies to every sample it writes: unity, so playback is audible.
pub const MONITOR_UNITY: f32 = 1.0;

/// The monitor gain when the monitor is muted (EDT-17). v1 switches instantly; a click-safe
/// ramp is deliberately out of scope, so a mute may pop on the device.
pub const MONITOR_MUTED: f32 = 0.0;

/// Slowest playback speed: real time, the first rung of the Slice 7 ladder (`1×`).
pub const MIN_PLAYBACK_RATE: f32 = PLAYBACK_RATES[0];

/// Fastest playback speed: double time, the last rung of the Slice 7 ladder (`2×`).
pub const MAX_PLAYBACK_RATE: f32 = PLAYBACK_RATES[PLAYBACK_RATES.len() - 1];

/// How long the Cleanup audition blends the old audio into a swapped-in buffer (CLN-13).
pub const AUDITION_CROSSFADE_SECS: f64 = 0.008;

/// The gain a muted/unmuted monitor applies to the samples it writes.
fn monitor_gain(muted: bool) -> f32 {
    if muted { MONITOR_MUTED } else { MONITOR_UNITY }
}

/// A command from the UI thread to the shared [`Player`].
#[derive(Debug, Clone, Copy)]
enum Command {
    Play,
    Pause,
    Toggle,
    Stop,
    SeekFrames(usize),
    StopAt(Option<usize>),
    /// A loop range in device frames (Slice 7).
    SetLoopRange(Option<(usize, usize)>),
    /// Move the loop to `range` and the playhead to `frame` in one step (CLN-13), so the
    /// device callback can never see the new loop with the old playhead.
    Retarget {
        frame: usize,
        range: (usize, usize),
    },
}

/// Apply one UI command to the player's transport.
///
/// Split out from [`Output`] so command handling can be tested without opening
/// a device.
fn apply_command(player: &mut Player, command: Command) {
    // A seek moves the playhead off the frames a running audition crossfade was copied for.
    if matches!(command, Command::SeekFrames(_) | Command::Retarget { .. }) {
        player.cancel_fade();
    }
    let transport = player.transport_mut();
    match command {
        Command::Play => transport.play(),
        Command::Pause => transport.pause(),
        Command::Toggle => transport.toggle(),
        Command::Stop => transport.stop(),
        Command::SeekFrames(frame) => transport.seek_frames(frame),
        Command::StopAt(frame) => transport.set_stop_at(frame),
        Command::SetLoopRange(range) => transport.set_loop_range(range),
        Command::Retarget { frame, range } => {
            transport.set_loop_range(Some(range));
            transport.seek_frames(frame);
        }
    }
}

/// Everything that can go wrong opening or running the output device.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OutputError {
    /// The host reports no default output device.
    #[error("no audio output device is available")]
    NoDevice,
    /// The device name could not be read.
    #[error("could not read the output device description: {0}")]
    DeviceDescription(#[source] cpal::Error),
    /// Output devices could not be enumerated from the host.
    #[error("could not list audio output devices: {0}")]
    OutputDevices(#[source] cpal::Error),
    /// The explicitly requested output device is no longer connected or invalid.
    #[error("the selected output device is no longer available ({id})")]
    DeviceNotFound {
        /// Stable device identifier that could not be resolved.
        id: String,
    },
    /// The device's supported configurations could not be queried.
    #[error("could not query the output device's formats: {0}")]
    SupportedConfigs(#[source] cpal::Error),
    /// The device reports no usable sample-rate configuration at all.
    #[error("the output device has no usable configuration for {requested} Hz playback")]
    NoMatchingSampleRate {
        /// The take's sample rate, in Hz.
        requested: u32,
    },
    /// Configurations exist on the device but none uses a sample format
    /// this backend can write (32-bit float, 16-bit signed or 16-bit unsigned).
    #[error("the output device has no writable sample format for {requested} Hz playback")]
    NoSupportedSampleFormat {
        /// The take's sample rate, in Hz.
        requested: u32,
    },
    /// The output stream could not be built.
    #[error("could not build the output stream: {0}")]
    BuildStream(#[source] cpal::Error),
    /// The output stream could not be started.
    #[error("could not start the output stream: {0}")]
    PlayStream(#[source] cpal::Error),
}

/// The configuration negotiated between the take and the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NegotiatedConfig {
    sample_rate: u32,
    channels: u16,
    sample_format: SampleFormat,
}

/// A device configuration range in the form config selection works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfigRange {
    min_rate: u32,
    max_rate: u32,
    channels: u16,
    sample_format: SampleFormat,
}

impl ConfigRange {
    fn from_cpal(range: &cpal::SupportedStreamConfigRange) -> Self {
        Self {
            min_rate: range.min_sample_rate(),
            max_rate: range.max_sample_rate(),
            channels: range.channels(),
            sample_format: range.sample_format(),
        }
    }
}

/// Prefer 32-bit float, then 16-bit signed, then 16-bit unsigned. `None` means
/// this backend cannot write that format.
fn format_priority(format: SampleFormat) -> Option<u8> {
    match format {
        SampleFormat::F32 => Some(0),
        SampleFormat::I16 => Some(1),
        SampleFormat::U16 => Some(2),
        _ => None,
    }
}

/// Choose the best supported configuration for `target_rate`.
///
/// Prefers an exact sample-rate match (`distance == 0`), otherwise the closest
/// supported rate the device offers (which [`Output`] resamples to via
/// `aura-dsp`). Within equal rate distance, prefers a writable sample format
/// (float first) and then the channel count closest to stereo. Ties keep the
/// first range in device order, so the choice is deterministic.
fn select_config(
    ranges: &[ConfigRange],
    target_rate: u32,
) -> Result<NegotiatedConfig, OutputError> {
    let mut best: Option<(u32, u8, u16, NegotiatedConfig)> = None;
    let mut saw_valid_range = false;

    for range in ranges {
        if range.channels == 0 || range.min_rate == 0 || range.max_rate < range.min_rate {
            continue;
        }
        saw_valid_range = true;

        let Some(priority) = format_priority(range.sample_format) else {
            continue;
        };
        let rate = target_rate.clamp(range.min_rate, range.max_rate);
        let rate_distance = rate.abs_diff(target_rate);
        let channel_distance = range.channels.abs_diff(2);
        let key = (rate_distance, priority, channel_distance);
        let better = best.is_none_or(|(br, bp, bc, _)| key < (br, bp, bc));
        if better {
            best = Some((
                rate_distance,
                priority,
                channel_distance,
                NegotiatedConfig {
                    sample_rate: rate,
                    channels: range.channels,
                    sample_format: range.sample_format,
                },
            ));
        }
    }

    if let Some((_, _, _, config)) = best {
        return Ok(config);
    }
    if saw_valid_range {
        return Err(OutputError::NoSupportedSampleFormat {
            requested: target_rate,
        });
    }
    Err(OutputError::NoMatchingSampleRate {
        requested: target_rate,
    })
}

/// Resample `wav` to `target_rate` using `aura-dsp`'s resampler when rates
/// differ; returns an `Arc::clone` with zero work when rates already match.
fn resample_wav(wav: &Arc<Wav>, target_rate: u32) -> Arc<Wav> {
    if wav.sample_rate == target_rate || wav.sample_rate == 0 || target_rate == 0 {
        return Arc::clone(wav);
    }
    let channels = usize::from(wav.channels);
    if channels == 0 || wav.samples.is_empty() {
        return Arc::new(Wav {
            sample_rate: target_rate,
            channels: wav.channels,
            samples: Vec::new(),
        });
    }
    let frames = wav.frames();
    let target_frames = scaled_len(frames, wav.sample_rate, target_rate);
    let samples = if channels == 1 {
        resample_to(&wav.samples, target_frames)
    } else {
        let mut out = vec![0.0_f32; target_frames * channels];
        let mut channel_buf = Vec::with_capacity(frames);
        for channel in 0..channels {
            channel_buf.clear();
            for frame in 0..frames {
                channel_buf.push(wav.samples[frame * channels + channel]);
            }
            let resampled = resample_to(&channel_buf, target_frames);
            for (frame, sample) in resampled.into_iter().enumerate() {
                out[frame * channels + channel] = sample;
            }
        }
        out
    };
    Arc::new(Wav {
        sample_rate: target_rate,
        channels: wav.channels,
        samples,
    })
}

/// Convert a frame index between `from_rate` and `to_rate`.
fn scale_frame(frame: usize, from_rate: u32, to_rate: u32) -> usize {
    if from_rate == 0 || to_rate == 0 || from_rate == to_rate {
        frame
    } else {
        scaled_len(frame, from_rate, to_rate)
    }
}

/// A take frame as a frame of the playback buffer: the take frame is divided by the
/// playback speed, then mapped from the take's rate to the device's (Slice 7).
fn take_to_device_frame(
    frame: usize,
    take_rate: u32,
    device_rate: u32,
    playback_rate: f32,
) -> usize {
    let scaled = (frame as f64 / f64::from(playback_rate)).round() as usize;
    scale_frame(scaled, take_rate, device_rate)
}

/// The inverse of [`take_to_device_frame`], so callers only ever see take frames however
/// the buffer was prepared (Slice 7).
fn device_to_take_frame(
    frame: usize,
    take_rate: u32,
    device_rate: u32,
    playback_rate: f32,
) -> usize {
    let scaled = scale_frame(frame, device_rate, take_rate);
    (scaled as f64 * f64::from(playback_rate)).round() as usize
}

/// The playback rate the buffer in the player was actually prepared at (Slice 7).
///
/// A speed change runs on a worker thread: the buffer is swapped in before the UI
/// polls the change, so the frame mapping must follow the installed rate the moment
/// it lands. `installed` stores that rate's `f32` bits, or zero when no install has
/// happened and `playback_rate` is still the truth.
fn active_rate(playback_rate: f32, installed: &AtomicU32) -> f32 {
    let bits = installed.load(Ordering::Acquire);
    if bits == 0 {
        playback_rate
    } else {
        f32::from_bits(bits)
    }
}

/// Take seconds as a take frame index, rounded and clamped the way
/// [`Transport::seek_secs`](crate::Transport::seek_secs) clamps (Slice 7).
fn take_frame_for_secs(secs: f64, take_rate: u32) -> usize {
    if secs.is_nan() {
        0
    } else {
        // Saturating float-to-int cast: +inf and huge values become `usize::MAX` and
        // are clamped by the transport's seek.
        (secs.max(0.0) * f64::from(take_rate)).round() as usize
    }
}

/// Build the buffer playback actually reads: `source` time-scaled to `playback_rate`
/// (natural pitch, Slice 7) and then resampled to the device's rate.
///
/// At `1×` and a matching device rate this is a zero-copy clone of `source`, so the
/// default path does no work at all.
fn prepare_playback_wav(source: &Arc<Wav>, device_rate: u32, playback_rate: f32) -> Arc<Wav> {
    let stretched = if playback_rate > 1.01 {
        stretch_wav(source, playback_rate)
    } else {
        Arc::clone(source)
    };
    resample_wav(&stretched, device_rate)
}

/// Time-scale every channel of `wav` by `rate` with the speech stretcher (Slice 7).
///
/// Aura is mono-first (D-10), but a multi-channel WAV is stretched channel by
/// channel so the channel layout and duration stay aligned.
fn stretch_wav(wav: &Arc<Wav>, rate: f32) -> Arc<Wav> {
    let channels = usize::from(wav.channels);
    if channels == 0 || wav.samples.is_empty() {
        return Arc::new(Wav {
            sample_rate: wav.sample_rate,
            channels: wav.channels,
            samples: Vec::new(),
        });
    }
    let frames = wav.frames();
    let mut stretched: Vec<Vec<f32>> = Vec::with_capacity(channels);
    let mut channel_buf = Vec::with_capacity(frames);
    for channel in 0..channels {
        channel_buf.clear();
        for frame in 0..frames {
            channel_buf.push(wav.samples[frame * channels + channel]);
        }
        stretched.push(time_scale_speech(&channel_buf, wav.sample_rate, rate));
    }
    let target = stretched.iter().map(Vec::len).min().unwrap_or(0);
    let mut samples = vec![0.0_f32; target * channels];
    for (channel, scaled) in stretched.into_iter().enumerate() {
        for (frame, sample) in scaled.into_iter().take(target).enumerate() {
            samples[frame * channels + channel] = sample;
        }
    }
    Arc::new(Wav {
        sample_rate: wav.sample_rate,
        channels: wav.channels,
        samples,
    })
}

/// Install an already-prepared playback buffer at `new_rate`, keeping the take-frame
/// position, the play state and the loop range (Slice 7).
///
/// The caller prepared `playback_wav` from the source `Arc` whose pointer is
/// `source_ptr`, outside the player lock. This takes the lock exactly once and, while
/// holding it, re-checks `generation` against `my_generation` and that pointer against
/// the player's current source: a newer speed request, or a newer render installed by
/// [`Output::adopt`] or [`Output::sync`], supersedes this buffer, so it is discarded
/// without touching the player and without publishing a rate. The player's current
/// frames are frames of the `old_rate` buffer, so they are mapped back to take frames
/// and then forward through `new_rate`.
///
/// The install and the publish of `new_rate` into `installed` share the same lock, so
/// a cancel on the UI thread can never land between them: the buffer and the frame
/// mapping always agree. Returns whether the buffer was installed.
#[allow(clippy::too_many_arguments)]
fn install_rate_blocking_if_current(
    shared: &Mutex<Player>,
    playback_wav: Arc<Wav>,
    source_ptr: usize,
    take_rate: u32,
    device_rate: u32,
    old_rate: f32,
    new_rate: f32,
    generation: &AtomicU64,
    my_generation: u64,
    installed: &AtomicU32,
) -> bool {
    let mut player = lock_recover(shared);
    if generation.load(Ordering::Acquire) != my_generation
        || Arc::as_ptr(player.source_wav()) as usize != source_ptr
    {
        return false;
    }
    let playing = player.transport().is_playing();
    let take_position = device_to_take_frame(
        player.transport().position_frames(),
        take_rate,
        device_rate,
        old_rate,
    );
    let take_loop = player.transport().loop_range().map(|(start, end)| {
        (
            device_to_take_frame(start, take_rate, device_rate, old_rate),
            device_to_take_frame(end, take_rate, device_rate, old_rate),
        )
    });

    let position = take_to_device_frame(take_position, take_rate, device_rate, new_rate);
    let loop_range = take_loop.map(|(start, end)| {
        (
            take_to_device_frame(start, take_rate, device_rate, new_rate),
            take_to_device_frame(end, take_rate, device_rate, new_rate),
        )
    });
    player.replace_playback(playback_wav, position, playing, loop_range);
    // Publish the installed rate before unlocking, so the frame mapping follows the
    // buffer in the same critical section that swapped it in.
    installed.store(new_rate.to_bits(), Ordering::Release);
    true
}

/// Rebuild the playback buffer at `new_rate` and install it, on a worker thread (Slice 7).
///
/// The WSOLA stretch plus resample of a whole take must never run on the UI thread: that
/// is what froze the window when the speed changed. The caller's only work is this spawn.
/// `generation` is compared before the stretch (to skip obvious waste) and again under the
/// player lock at install, together with the source pointer, so a newer speed request or a
/// newer render discards this job; only the install that lands publishes into `installed`.
///
/// A render can land between the request and the install ([`Output::adopt`], [`Output::sync`])
/// while the generation is unchanged, so the first install is discarded on the source pointer.
/// That must not strand the request: the job retries once against the player's *current*
/// source. If that also fails, it records `my_generation` in `rate_aborted`, so
/// [`Output::poll_playback_rate`] can clear the pending state and retry from the UI thread;
/// either way the pending speed and the poll's wake always settle.
///
/// Too many arguments is accepted here: the job is a plain function of its inputs, and
/// bundling them into a struct would only add a type with no behaviour.
#[allow(clippy::too_many_arguments)]
fn spawn_rate_job(
    shared: Arc<Mutex<Player>>,
    source: Arc<Wav>,
    take_rate: u32,
    device_rate: u32,
    old_rate: f32,
    new_rate: f32,
    generation: Arc<AtomicU64>,
    my_generation: u64,
    installed: Arc<AtomicU32>,
    rate_aborted: Arc<AtomicU64>,
) -> std::thread::JoinHandle<()> {
    let source_ptr = Arc::as_ptr(&source) as usize;
    std::thread::spawn(move || {
        if generation.load(Ordering::Acquire) != my_generation {
            return;
        }
        let playback_wav = prepare_playback_wav(&source, device_rate, new_rate);
        if install_rate_blocking_if_current(
            &shared,
            playback_wav,
            source_ptr,
            take_rate,
            device_rate,
            old_rate,
            new_rate,
            &generation,
            my_generation,
            &installed,
        ) {
            return;
        }
        // The install was discarded. If the generation is gone a newer request owns the
        // pending speed, so this job is done. Otherwise a render replaced the player's
        // source while we stretched: retry once against that current source.
        if generation.load(Ordering::Acquire) != my_generation {
            return;
        }
        // Clone the `Arc` and take its pointer under one short lock, so the stretch below
        // runs without holding the player lock and cannot block the audio callback.
        let (retry_source, retry_ptr) = {
            let player = lock_recover(&shared);
            let retry_source = Arc::clone(player.source_wav());
            let retry_ptr = Arc::as_ptr(&retry_source) as usize;
            (retry_source, retry_ptr)
        };
        let retry_wav = prepare_playback_wav(&retry_source, device_rate, new_rate);
        if !install_rate_blocking_if_current(
            &shared,
            retry_wav,
            retry_ptr,
            take_rate,
            device_rate,
            old_rate,
            new_rate,
            &generation,
            my_generation,
            &installed,
        ) && generation.load(Ordering::Acquire) == my_generation
        {
            // The retry also lost its source, still under our generation: hand the request
            // back to the UI so the pending state is cleared and retried against the source
            // the player holds by then.
            rate_aborted.store(my_generation, Ordering::Release);
        }
    })
}

/// Request a 10 ms fixed buffer when the device's range allows it, otherwise
/// let the backend pick its default.
fn select_buffer_size(supported: &SupportedBufferSize, sample_rate: u32) -> BufferSize {
    let target = sample_rate / (1_000 / TARGET_BUFFER_MS);
    match supported {
        SupportedBufferSize::Range { min, max }
            if target > 0 && *min <= target && target <= *max =>
        {
            BufferSize::Fixed(target)
        }
        _ => BufferSize::Default,
    }
}

/// Map one frame of `src` (`src_channels` samples) into `dst` (`dst_channels`).
///
/// - mono → any: duplicate to every device channel;
/// - stereo → mono: average left and right (downmix);
/// - stereo → stereo: left/right unchanged;
/// - stereo → more: left/right then silence;
/// - anything else: silence.
fn map_frame(src: &[f32], dst: &mut [f32], src_channels: usize, dst_channels: usize) {
    match (src_channels, dst_channels) {
        (1, _) => dst.fill(src[0]),
        (2, 1) => dst[0] = (src[0] + src[1]) * 0.5,
        (2, 2) => {
            dst[0] = src[0];
            dst[1] = src[1];
        }
        (2, _) => {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2..].fill(0.0);
        }
        _ => dst.fill(0.0),
    }
}

/// Map interleaved `src` (`src_channels`) into interleaved `dst`
/// (`dst_channels`). `dst` is zero-filled first, so unwritten frames are
/// silent. Returns the number of frames written. No allocation.
fn map_channels(src: &[f32], src_channels: usize, dst: &mut [f32], dst_channels: usize) -> usize {
    dst.fill(0.0);
    if src_channels == 0 || dst_channels == 0 {
        return 0;
    }
    let frames = (src.len() / src_channels).min(dst.len() / dst_channels);
    for (frame_src, frame_dst) in src
        .chunks_exact(src_channels)
        .zip(dst.chunks_exact_mut(dst_channels))
        .take(frames)
    {
        map_frame(frame_src, frame_dst, src_channels, dst_channels);
    }
    frames
}

/// Fill `dst` (interleaved, `device_channels`) from the shared player, mapping
/// the take's channels onto the device's and scaling every sample by `gain`.
///
/// Writes silence instead of blocking when the UI holds the lock (`WouldBlock`),
/// but recovers from a poisoned lock and keeps rendering. Never allocates.
/// `scratch` must hold at least one frame of take samples.
///
/// `gain` is the monitor gain (EDT-17): `1.0` plays, `0.0` mutes. It is applied to
/// the written samples only, after the pull, so muting never pauses the transport and
/// never touches the rendered take, export or the project.
///
/// `peak` receives the loudest absolute sample of each block as `f32` bits through
/// `fetch_max` (Slice 8), which [`Output::take_peak`] swaps back to zero. Like the
/// gain, the meter sees only what the device wrote.
fn render_into(
    shared: &Mutex<Player>,
    scratch: &mut [f32],
    dst: &mut [f32],
    take_channels: usize,
    device_channels: usize,
    gain: f32,
    peak: &AtomicU32,
) {
    dst.fill(0.0);
    if take_channels == 0 || device_channels == 0 {
        return;
    }
    let max_frames = scratch.len() / take_channels;
    if max_frames == 0 {
        return;
    }
    let mut player = match shared.try_lock() {
        Ok(guard) => guard,
        // A panic poisoned the lock; recover the state rather than mute forever.
        Err(TryLockError::Poisoned(poison)) => poison.into_inner(),
        // The UI thread holds the player: emit this buffer as silence rather
        // than block the audio thread. See the module docs.
        Err(_) => return,
    };

    let frame_count = dst.len() / device_channels;
    let mut done = 0;
    while done < frame_count {
        let frames = (frame_count - done).min(max_frames);
        let take = &mut scratch[..frames * take_channels];
        let written = player.pull(take);
        let written_frames = written / take_channels;
        let dst_chunk = &mut dst[done * device_channels..(done + frames) * device_channels];
        map_channels(
            &take[..written_frames * take_channels],
            take_channels,
            dst_chunk,
            device_channels,
        );
        if gain != MONITOR_UNITY {
            for sample in dst_chunk.iter_mut() {
                *sample *= gain;
            }
        }
        // Slice 8: publish the loudest written sample for Edit's output meter. The
        // fetch_max is the only extra work, so the callback still allocates nothing.
        let mut block_peak = 0.0_f32;
        for &sample in dst_chunk.iter() {
            block_peak = block_peak.max(sample.abs());
        }
        peak.fetch_max(block_peak.to_bits(), Ordering::Relaxed);
        done += frames;
    }
}

/// A sample type the output backend can write.
trait DeviceSample: SizedSample {
    /// Convert a mapped `f32` sample in `-1.0..=1.0` to the device type.
    fn from_unit(value: f32) -> Self;
}

/// Convert to `i16`: scale to the full-scale range, round to nearest, clamp.
fn to_i16(value: f32) -> i16 {
    let scaled = (value * 32_768.0).round();
    scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Convert to `u16`: scale with the `32_768` origin, round, clamp.
fn to_u16(value: f32) -> u16 {
    let scaled = (value * 32_768.0).round() + 32_768.0;
    scaled.clamp(0.0, f32::from(u16::MAX)) as u16
}

impl DeviceSample for f32 {
    fn from_unit(value: f32) -> Self {
        value
    }
}

impl DeviceSample for i16 {
    fn from_unit(value: f32) -> Self {
        to_i16(value)
    }
}

impl DeviceSample for u16 {
    fn from_unit(value: f32) -> Self {
        to_u16(value)
    }
}

/// Build a cpal output stream over `player`.
///
/// The callback pulls from `player` through the shared lock, maps the take's
/// channels onto the device's, applies the monitor gain and writes. It allocates
/// nothing and never blocks (it uses `try_lock`); see [`render_into`]. The monitor
/// gain is read once per callback from an atomic, so the UI never locks the audio
/// thread to mute, and the loudest written sample is folded into `peak` for Edit's
/// output meter (Slice 8).
fn build_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    player: Arc<Mutex<Player>>,
    take_channels: usize,
    monitor: Arc<AtomicU32>,
    peak: Arc<AtomicU32>,
) -> Result<cpal::Stream, OutputError>
where
    T: DeviceSample,
{
    let device_channels = usize::from(config.channels);
    // Buffers are allocated here, once, and moved into the callback.
    let mut scratch = vec![0.0_f32; CALLBACK_FRAMES * take_channels.max(1)];
    let mut device_buf = vec![0.0_f32; CALLBACK_FRAMES * device_channels.max(1)];
    let error_callback = |error: cpal::Error| {
        eprintln!("aura-audio: output stream error: {error}");
    };

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let gain = f32::from_bits(monitor.load(Ordering::Relaxed));
                let chunk_len = device_buf.len();
                let mut offset = 0;
                while offset < data.len() {
                    let len = (data.len() - offset).min(chunk_len);
                    let chunk = &mut device_buf[..len];
                    render_into(
                        &player,
                        &mut scratch,
                        chunk,
                        take_channels,
                        device_channels,
                        gain,
                        &peak,
                    );
                    for (slot, sample) in data[offset..offset + len].iter_mut().zip(chunk.iter()) {
                        *slot = T::from_unit(*sample);
                    }
                    offset += len;
                }
            },
            error_callback,
            Some(Duration::from_millis(1_000)),
        )
        .map_err(OutputError::BuildStream)
}

/// Summary of one available audio output device (Slice 10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDeviceInfo {
    /// Stable identifier from `cpal::Device::id()`, suitable for saving in settings.
    pub id: String,
    /// Human-readable device name shown in the output picker.
    pub name: String,
    /// Whether this device is currently the OS default output device.
    pub is_default: bool,
    /// Default output sample rate reported by the device, if available.
    pub default_sample_rate: Option<u32>,
}

/// List all available output devices, default device first and the rest sorted by name
/// (Slice 10). Mirrors `aura_record::list_input_devices`.
pub fn list_output_devices() -> Result<Vec<OutputDeviceInfo>, OutputError> {
    let host = cpal::default_host();
    let default_id = host
        .default_output_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());

    let mut devices = Vec::new();
    for device in host.output_devices().map_err(OutputError::OutputDevices)? {
        let Ok(id) = device.id().map(|id| id.to_string()) else {
            continue;
        };
        let Ok(description) = device.description() else {
            continue;
        };
        let default_sample_rate = device
            .default_output_config()
            .ok()
            .map(|config| config.sample_rate());
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(OutputDeviceInfo {
            id,
            name: description.name().to_owned(),
            is_default,
            default_sample_rate,
        });
    }
    sort_output_devices(&mut devices);
    Ok(devices)
}

/// Deterministic ordering for the output picker: OS default first, then case-insensitive
/// name, then stable ID as tiebreaker.
fn sort_output_devices(devices: &mut [OutputDeviceInfo]) {
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// A live output stream driving a [`Player`].
///
/// [`Output::new`] takes ownership of the [`Player`] (no copy of the rendered
/// samples), opens the default device and starts the stream; [`Output::open_device`]
/// opens a named device instead (Slice 10). The transport is paused, so the stream
/// emits silence until [`Output::play`]. Dropping the handle stops the stream.
pub struct Output {
    stream: cpal::Stream,
    player: Arc<Mutex<Player>>,
    /// The monitor gain the callback reads, as `f32` bits (EDT-17). Shared with the
    /// device callback so a mute is one relaxed store and never locks the audio thread.
    monitor: Arc<AtomicU32>,
    /// The loudest written sample since the last [`Output::take_peak`], as `f32` bits
    /// (Slice 8). Shared with the device callback like `monitor`, so Edit's meter
    /// never locks the audio thread.
    peak: Arc<AtomicU32>,
    /// Stable identifier of the open device, if the backend reports one (Slice 10).
    device_id: Option<String>,
    device_name: String,
    /// Sample rate of the take (project) frames exposed to callers.
    take_rate: u32,
    /// Negotiated sample rate of the output stream.
    sample_rate: u32,
    channels: u16,
    buffer_size: Option<u32>,
    buffer_fixed: bool,
    /// Playback speed multiplier (`1.0..=2.0`, Slice 7). Playback-only view state: the
    /// take, its frames, its edit list and export never see it.
    playback_rate: f32,
    /// The speed a worker is preparing right now, if any (Slice 7). The old buffer keeps
    /// playing until the new one is installed, so the window never freezes.
    pending_rate: Option<f32>,
    /// The generation that [`Output::pending_rate`] belongs to, so a job that could not
    /// install can be told apart from a superseded one (Slice 7).
    pending_generation: u64,
    /// Bumped on every speed request so a superseded worker discards its result.
    rate_generation: Arc<AtomicU64>,
    /// The rate of the buffer a finished worker installed, as `f32` bits; zero means the
    /// mapping should use [`Output::playback_rate`].
    rate_installed: Arc<AtomicU32>,
    /// The generation of a speed job whose install was discarded because the source kept
    /// changing (zero means none), so [`Output::poll_playback_rate`] can retry it (Slice 7).
    rate_aborted: Arc<AtomicU64>,
}

impl Output {
    /// Open the default output device and take ownership of `player`.
    ///
    /// Prefers the take's exact sample rate; when the device only supports
    /// other rates, resamples playback audio to the closest writable rate so
    /// playback runs at true speed on any hardware.
    pub fn new(player: Player) -> Result<Self, OutputError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(OutputError::NoDevice)?;
        Self::from_device(player, device)
    }

    /// Open a specific output device by the [`OutputDeviceInfo::id`] that [`list_output_devices`]
    /// returned (Slice 10).
    pub fn open_device(player: Player, device_id: &str) -> Result<Self, OutputError> {
        let host = cpal::default_host();
        let parsed = DeviceId::from_str(device_id).map_err(|_| OutputError::DeviceNotFound {
            id: device_id.to_owned(),
        })?;
        let device = host
            .device_by_id(&parsed)
            .ok_or_else(|| OutputError::DeviceNotFound {
                id: device_id.to_owned(),
            })?;
        Self::from_device(player, device)
    }

    /// Open `device` and take ownership of `player`: the shared tail of [`Output::new`] and
    /// [`Output::open_device`].
    fn from_device(mut player: Player, device: cpal::Device) -> Result<Self, OutputError> {
        let take_rate = player.preview().sample_rate();
        let take_channels = usize::from(player.preview().channels()).max(1);

        let device_id = device.id().ok().map(|id| id.to_string());
        let device_name = device
            .description()
            .map_err(OutputError::DeviceDescription)?
            .name()
            .to_owned();

        let supported: Vec<cpal::SupportedStreamConfigRange> = device
            .supported_output_configs()
            .map_err(OutputError::SupportedConfigs)?
            .collect();
        let ranges: Vec<ConfigRange> = supported.iter().map(ConfigRange::from_cpal).collect();
        let negotiated = select_config(&ranges, take_rate)?;

        let chosen = supported
            .iter()
            .find(|range| {
                range.min_sample_rate() <= negotiated.sample_rate
                    && negotiated.sample_rate <= range.max_sample_rate()
                    && range.channels() == negotiated.channels
                    && range.sample_format() == negotiated.sample_format
            })
            .copied()
            .ok_or(OutputError::NoMatchingSampleRate {
                requested: take_rate,
            })?;

        if take_rate != negotiated.sample_rate {
            let resampled = resample_wav(player.preview().wav(), negotiated.sample_rate);
            player.install_resampled(resampled, take_rate, negotiated.sample_rate);
        }

        let requested_buffer = select_buffer_size(chosen.buffer_size(), negotiated.sample_rate);
        let config = StreamConfig {
            channels: negotiated.channels,
            sample_rate: negotiated.sample_rate,
            buffer_size: requested_buffer,
        };
        let buffer_fixed = matches!(requested_buffer, BufferSize::Fixed(_));

        let shared = Arc::new(Mutex::new(player));
        let monitor = Arc::new(AtomicU32::new(MONITOR_UNITY.to_bits()));
        let peak = Arc::new(AtomicU32::new(0));
        let stream = match negotiated.sample_format {
            SampleFormat::F32 => build_stream::<f32>(
                &device,
                config,
                Arc::clone(&shared),
                take_channels,
                Arc::clone(&monitor),
                Arc::clone(&peak),
            )?,
            SampleFormat::I16 => build_stream::<i16>(
                &device,
                config,
                Arc::clone(&shared),
                take_channels,
                Arc::clone(&monitor),
                Arc::clone(&peak),
            )?,
            SampleFormat::U16 => build_stream::<u16>(
                &device,
                config,
                Arc::clone(&shared),
                take_channels,
                Arc::clone(&monitor),
                Arc::clone(&peak),
            )?,
            // select_config only returns writable formats, so this is defensive.
            _ => {
                return Err(OutputError::NoSupportedSampleFormat {
                    requested: take_rate,
                });
            }
        };
        let buffer_size = stream.buffer_size().ok();

        // Streams start stopped; start it so the callback runs. The transport is
        // still paused, so the first buffers are silence until `play`.
        stream.play().map_err(OutputError::PlayStream)?;

        Ok(Self {
            stream,
            player: shared,
            monitor,
            peak,
            device_id,
            device_name,
            take_rate,
            sample_rate: negotiated.sample_rate,
            channels: negotiated.channels,
            buffer_size,
            buffer_fixed,
            playback_rate: MIN_PLAYBACK_RATE,
            pending_rate: None,
            pending_generation: 0,
            rate_generation: Arc::new(AtomicU64::new(0)),
            rate_installed: Arc::new(AtomicU32::new(0)),
            rate_aborted: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Human-readable name of the negotiated output device.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Stable identifier of the open device, if the backend reports one (Slice 10).
    pub fn device_id(&self) -> Option<&str> {
        self.device_id.as_deref()
    }

    /// Negotiated device sample rate, in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Negotiated device channel count.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Frames per callback the backend reports, if it can be queried.
    pub fn buffer_size(&self) -> Option<u32> {
        self.buffer_size
    }

    /// Whether the stream requested a fixed 10 ms buffer (rather than the
    /// backend default).
    pub fn buffer_is_fixed(&self) -> bool {
        self.buffer_fixed
    }

    /// Refresh the shared player from `project`, applying any new edits and
    /// resampling to the device's sample rate when needed.
    ///
    /// Reuses [`Player::sync`], which re-renders the edit list and keeps a
    /// paused transport at a clamped position. Returns whether a re-render
    /// happened.
    pub fn sync(&self, project: &Project) -> bool {
        sync_player(
            &self.player,
            project,
            self.sample_rate,
            self.active_playback_rate(),
        )
    }

    /// Adopt an already-rendered take into the shared player without rendering (D-18).
    ///
    /// When the device's sample rate differs from the take's rate, resampling runs
    /// before taking the player lock so the audio callback is not blocked.
    pub fn adopt(&self, project: &Project, rendered: Arc<Wav>) -> bool {
        adopt_player(
            &self.player,
            project,
            rendered,
            self.sample_rate,
            self.active_playback_rate(),
        )
    }

    /// Start playback from the current position (EDT-21).
    pub fn play(&self) {
        self.run(Command::Play);
    }

    /// Pause playback, keeping the position.
    pub fn pause(&self) {
        self.run(Command::Pause);
    }

    /// Toggle play/pause (EDT-21).
    pub fn toggle(&self) {
        self.run(Command::Toggle);
    }

    /// Stop (EDT-22): the first stop returns to the play start, a second to 0.
    pub fn stop(&self) {
        self.run(Command::Stop);
    }

    /// Seek to `secs`, clamped to the take. Keeps the play state.
    ///
    /// Seconds are of the take, so the seek goes through [`Self::seek_frames`] and lands
    /// correctly at every playback speed (Slice 7).
    pub fn seek_secs(&self, secs: f64) {
        let frame = take_frame_for_secs(secs, self.take_rate);
        self.seek_frames(frame);
    }

    /// Seek to `frame` (in take frames), clamped to the take. Keeps the play state.
    pub fn seek_frames(&self, frame: usize) {
        let device_frame = self.take_to_device_frame(frame);
        self.run(Command::SeekFrames(device_frame));
    }

    /// Stop this play run at `frame` (in take frames), or clear the limit with `None`.
    pub fn set_stop_at(&self, frame: Option<usize>) {
        let device_frame = frame.map(|frame| self.take_to_device_frame(frame));
        self.run(Command::StopAt(device_frame));
    }

    /// Loop `start..end` (in take frames, clamped to the take) until cleared (Slice 7).
    ///
    /// Pass `None` or an empty range to stop looping.
    pub fn set_loop_range(&self, range: Option<(usize, usize)>) {
        let device_range = range.map(|(start, end)| {
            (
                self.take_to_device_frame(start),
                self.take_to_device_frame(end),
            )
        });
        self.run(Command::SetLoopRange(device_range));
    }

    /// Replace the playing audition buffer with `buffer`, keeping the play state, the position
    /// and the loop range, and crossfading over [`AUDITION_CROSSFADE_SECS`] so the swap never
    /// clicks (CLN-13, D-29).
    ///
    /// `buffer` must have the same layout as the one it replaces (the Cleanup audition keeps
    /// `Original | Cleaned | Removed` segments of fixed length), so a frame index means the same
    /// thing before and after. The buffer is resampled to the device rate here, on the calling
    /// thread, never in the device callback.
    pub fn swap_buffer(&self, buffer: Arc<Wav>) {
        let playback = resample_wav(&buffer, self.sample_rate);
        let frames = (f64::from(self.sample_rate) * AUDITION_CROSSFADE_SECS).round() as usize;
        // Take the replaced buffer out under the lock and free it after: the device callback
        // only `try_lock`s and writes silence when it loses, so the lock must stay short.
        let previous = self.lock_player().swap_audition(playback, frames);
        drop(previous);
    }

    /// Move the loop to `range` and the playhead to `frame` (take frames) in one step
    /// (CLN-13). Used to flip the audition between its halves without a callback landing
    /// between a separate loop change and seek.
    pub fn retarget(&self, range: (usize, usize), frame: usize) {
        let device_range = (
            self.take_to_device_frame(range.0),
            self.take_to_device_frame(range.1),
        );
        let device_frame = self.take_to_device_frame(frame);
        self.run(Command::Retarget {
            frame: device_frame,
            range: device_range,
        });
    }

    /// Change the playback speed (`1×`–`2×`, natural pitch, Slice 7).
    ///
    /// The playback buffer is rebuilt from the take-rate render on a worker thread, keeping
    /// the current take-frame position, the play state and the loop range. Nothing here
    /// stretches audio: a whole-take WSOLA used to run on the UI thread and froze the window
    /// for the length of the take, so the request only clones an `Arc` and spawns. The old
    /// buffer keeps playing until [`Self::poll_playback_rate`] sees the new one installed.
    /// The take, its length, its edit list and export are untouched.
    ///
    /// The active rate, the source and the generation bump are taken under the player lock,
    /// so a worker's install-and-publish cannot interleave with a request or a cancel.
    pub fn set_playback_rate(&mut self, rate: f32) {
        let rate = if rate.is_finite() {
            rate.clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
        } else {
            MIN_PLAYBACK_RATE
        };
        if self
            .pending_rate
            .is_some_and(|pending| (rate - pending).abs() < f32::EPSILON)
        {
            return;
        }
        // Snapshot under the player lock: an install holds the lock while it swaps the
        // buffer and publishes its rate, so this sees them together, and the generation
        // bump below cannot interleave with one.
        let guard = self.lock_player();
        let active = self.active_playback_rate();
        if (rate - active).abs() < f32::EPSILON {
            // Back to the speed already installed: cancel an in-flight change so a fast
            // `1×` → `2×` → `1×` does not leave the buffer at a stale speed.
            self.rate_generation.fetch_add(1, Ordering::AcqRel);
            drop(guard);
            self.pending_rate = None;
            self.pending_generation = 0;
            return;
        }
        let source = Arc::clone(guard.source_wav());
        let my_generation = self.rate_generation.fetch_add(1, Ordering::AcqRel) + 1;
        drop(guard);

        self.pending_rate = Some(rate);
        self.pending_generation = my_generation;
        // The handle is dropped on purpose: the worker owns the job and publishes its result.
        drop(spawn_rate_job(
            Arc::clone(&self.player),
            source,
            self.take_rate,
            self.sample_rate,
            active,
            rate,
            Arc::clone(&self.rate_generation),
            my_generation,
            Arc::clone(&self.rate_installed),
            Arc::clone(&self.rate_aborted),
        ));
    }

    /// Take a finished speed change, if one landed (Slice 7). Returns whether it did.
    ///
    /// The worker installs the buffer and publishes its rate; this makes that rate the
    /// active one and clears the pending request, so Edit can redraw a settled control.
    ///
    /// If the worker could not install because a render replaced the source under it, it
    /// records its generation in `rate_aborted`. This clears the pending state (ending the
    /// 16 ms wake) and retries the speed from here against the source the player now holds.
    pub fn poll_playback_rate(&mut self) -> bool {
        let Some(pending) = self.pending_rate else {
            return false;
        };
        if self.rate_aborted.load(Ordering::Acquire) == self.pending_generation {
            self.pending_rate = None;
            self.pending_generation = 0;
            self.rate_aborted.store(0, Ordering::Release);
            self.rate_installed.store(0, Ordering::Release);
            // Nothing to retry when the buffer is already at the requested speed.
            if (pending - self.active_playback_rate()).abs() < f32::EPSILON {
                return false;
            }
            self.set_playback_rate(pending);
            return true;
        }
        let bits = self.rate_installed.load(Ordering::Acquire);
        if bits == 0 {
            return false;
        }
        let installed = f32::from_bits(bits);
        if (installed - pending).abs() >= 1e-6 {
            return false;
        }
        self.playback_rate = installed;
        self.pending_rate = None;
        self.pending_generation = 0;
        self.rate_installed.store(0, Ordering::Release);
        true
    }

    /// The speed a worker is still preparing, if any (Slice 7).
    pub fn pending_playback_rate(&self) -> Option<f32> {
        self.pending_rate
    }

    /// The playback speed the transport is running at (Slice 7).
    pub fn playback_rate(&self) -> f32 {
        self.active_playback_rate()
    }

    /// The rate the buffer in the player is actually at: one a finished worker published,
    /// otherwise [`Output::playback_rate`] (Slice 7).
    fn active_playback_rate(&self) -> f32 {
        active_rate(self.playback_rate, &self.rate_installed)
    }

    /// Whether playback is currently running.
    pub fn is_playing(&self) -> bool {
        self.lock_player().transport().is_playing()
    }

    /// Mute or unmute the monitor (EDT-17): the device callback scales what it writes,
    /// so playback keeps advancing and export and the project are untouched.
    ///
    /// v1 switches instantly between 0.0 and 1.0. There is no click-safe ramp; a mute
    /// while audio is playing may pop. That is accepted for now.
    pub fn set_monitor_muted(&self, muted: bool) {
        self.monitor
            .store(monitor_gain(muted).to_bits(), Ordering::Relaxed);
    }

    /// Whether the monitor is muted.
    pub fn is_monitor_muted(&self) -> bool {
        f32::from_bits(self.monitor.load(Ordering::Relaxed)) == MONITOR_MUTED
    }

    /// The monitor gain the callback currently applies: 1.0 playing, 0.0 muted.
    pub fn monitor_gain(&self) -> f32 {
        f32::from_bits(self.monitor.load(Ordering::Relaxed))
    }

    /// Read and clear the loudest output sample since the previous call (Slice 8).
    ///
    /// Edit polls this for its `OUT` meter. The value is what the monitor wrote,
    /// so a muted monitor reports silence; it never reflects the take or export.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    /// Current position, in take frames.
    pub fn position_frames(&self) -> usize {
        let device_frame = self.lock_player().transport().position_frames();
        self.device_to_take_frame(device_frame)
    }

    /// Current position, in seconds of the take.
    pub fn position_secs(&self) -> f64 {
        if self.take_rate == 0 {
            0.0
        } else {
            self.position_frames() as f64 / f64::from(self.take_rate)
        }
    }

    /// A take frame as a frame of the playback buffer: the take frame is divided by
    /// the playback speed, then mapped from the take's rate to the device's (Slice 7).
    fn take_to_device_frame(&self, frame: usize) -> usize {
        take_to_device_frame(
            frame,
            self.take_rate,
            self.sample_rate,
            self.active_playback_rate(),
        )
    }

    /// The inverse of [`Self::take_to_device_frame`], so callers only ever see take
    /// frames however the buffer was prepared (Slice 7).
    fn device_to_take_frame(&self, frame: usize) -> usize {
        device_to_take_frame(
            frame,
            self.take_rate,
            self.sample_rate,
            self.active_playback_rate(),
        )
    }

    fn run(&self, command: Command) {
        let mut player = self.lock_player();
        apply_command(&mut player, command);
    }

    /// Lock the shared player, recovering from a poisoned mutex so a panic on
    /// one thread never wedges playback.
    fn lock_player(&self) -> std::sync::MutexGuard<'_, Player> {
        lock_recover(&self.player)
    }
}

/// Lock a mutex, recovering the guard if a panic poisoned it.
fn lock_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Refresh the shared player from `project` at `device_rate` (see [`Output::sync`]),
/// testable without a device.
fn sync_player(
    shared: &Mutex<Player>,
    project: &Project,
    device_rate: u32,
    playback_rate: f32,
) -> bool {
    if !lock_recover(shared).preview().is_stale(project) {
        return false;
    }
    let rendered = Arc::new(project.render());
    let playback_wav = prepare_playback_wav(&rendered, device_rate, playback_rate);
    lock_recover(shared).adopt_resampled(project, rendered, playback_wav)
}

/// Adopt a pre-rendered take into the shared player at `device_rate` (see [`Output::adopt`]),
/// testable without a device.
fn adopt_player(
    shared: &Mutex<Player>,
    project: &Project,
    rendered: Arc<Wav>,
    device_rate: u32,
    playback_rate: f32,
) -> bool {
    let source_ptr = Arc::as_ptr(&rendered) as usize;
    {
        let player = lock_recover(shared);
        if player.preview().source_ptr_matches(source_ptr) && !player.preview().is_stale(project) {
            return false;
        }
    }
    let playback_wav = prepare_playback_wav(&rendered, device_rate, playback_rate);
    lock_recover(shared).adopt_resampled(project, rendered, playback_wav)
}

impl Drop for Output {
    fn drop(&mut self) {
        // Stop the stream before the player is released. Ignore the result:
        // a device that already went away has nothing left to stop.
        let _ = self.stream.pause();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_doc::{Edit, Project, Range};
    use aura_io::Wav;

    const RATE: u32 = 48_000;

    fn player(samples: &[f32], channels: u16) -> Player {
        let project = Project::new(Wav {
            sample_rate: RATE,
            channels,
            samples: samples.to_vec(),
        });
        Player::new(&project)
    }

    fn range(
        min_rate: u32,
        max_rate: u32,
        channels: u16,
        sample_format: SampleFormat,
    ) -> ConfigRange {
        ConfigRange {
            min_rate,
            max_rate,
            channels,
            sample_format,
        }
    }

    fn map(src: &[f32], src_channels: usize, dst_channels: usize) -> Vec<f32> {
        let frames = src.len() / src_channels;
        let mut dst = vec![0.0; frames * dst_channels];
        map_channels(src, src_channels, &mut dst, dst_channels);
        dst
    }

    #[test]
    fn mono_duplicates_to_every_device_channel() {
        assert_eq!(
            map(&[0.5, -0.5], 1, 2),
            vec![0.5, 0.5, -0.5, -0.5],
            "mono is copied to left and right"
        );
        assert_eq!(
            map(&[0.25], 1, 4),
            vec![0.25; 4],
            "mono fills four channels"
        );
    }

    #[test]
    fn stereo_downmixes_to_mono_by_averaging() {
        let out = map(&[1.0, 0.0, 0.5, -0.5], 2, 1);
        assert_eq!(out, vec![0.5, 0.0], "stereo averages to mono");
    }

    #[test]
    fn stereo_keeps_lr_and_silences_extra_channels() {
        assert_eq!(
            map(&[0.1, 0.2, 0.3, 0.4], 2, 4),
            vec![0.1, 0.2, 0.0, 0.0, 0.3, 0.4, 0.0, 0.0],
            "surround channels beyond L/R stay silent"
        );
    }

    #[test]
    fn select_config_picks_the_matching_rate() {
        let ranges = [
            range(44_100, 44_100, 2, SampleFormat::F32),
            range(48_000, 48_000, 2, SampleFormat::F32),
        ];
        let chosen = select_config(&ranges, RATE).expect("48000 is offered");
        assert_eq!(
            chosen,
            NegotiatedConfig {
                sample_rate: RATE,
                channels: 2,
                sample_format: SampleFormat::F32,
            }
        );
    }

    #[test]
    fn select_config_falls_back_to_closest_rate_for_resampling() {
        let ranges = [
            range(44_100, 44_100, 2, SampleFormat::F32),
            range(96_000, 96_000, 2, SampleFormat::F32),
        ];
        let chosen = select_config(&ranges, RATE).expect("44.1 kHz is closest to 48 kHz");
        assert_eq!(
            chosen,
            NegotiatedConfig {
                sample_rate: 44_100,
                channels: 2,
                sample_format: SampleFormat::F32,
            }
        );

        let error = select_config(&[], RATE).expect_err("empty ranges cannot negotiate");
        assert!(
            matches!(
                error,
                OutputError::NoMatchingSampleRate { requested: 48_000 }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn select_config_without_writable_format_is_a_typed_error() {
        let ranges = [range(44_100, 48_000, 2, SampleFormat::F64)];
        let error = select_config(&ranges, RATE).expect_err("f64 is not writable");
        assert!(
            matches!(
                error,
                OutputError::NoSupportedSampleFormat { requested: 48_000 }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn select_config_prefers_float_then_stereo() {
        let ranges = [
            range(48_000, 48_000, 2, SampleFormat::I16),
            range(48_000, 48_000, 8, SampleFormat::F32),
            range(48_000, 48_000, 2, SampleFormat::F32),
        ];
        let chosen = select_config(&ranges, RATE).expect("a match exists");
        assert_eq!(chosen.sample_format, SampleFormat::F32, "float wins");
        assert_eq!(chosen.channels, 2, "stereo is preferred over 8 channels");
    }

    #[test]
    fn selects_a_ten_ms_buffer_when_the_range_allows_it() {
        let supported = SupportedBufferSize::Range { min: 256, max: 512 };
        assert_eq!(
            select_buffer_size(&supported, RATE),
            BufferSize::Fixed(480),
            "480 frames is 10 ms at 48 kHz"
        );
    }

    #[test]
    fn keeps_the_default_buffer_when_the_range_is_too_narrow() {
        let supported = SupportedBufferSize::Range {
            min: 512,
            max: 1_024,
        };
        assert_eq!(
            select_buffer_size(&supported, RATE),
            BufferSize::Default,
            "480 frames is outside the range"
        );
        assert_eq!(
            select_buffer_size(&SupportedBufferSize::Unknown, RATE),
            BufferSize::Default,
            "an unknown range falls back to the default"
        );
    }

    #[test]
    fn converts_f32_to_i16_by_rounding_and_clamping() {
        assert_eq!(to_i16(0.0), 0);
        assert_eq!(to_i16(1.0), i16::MAX, "+1.0 clamps to full scale");
        assert_eq!(
            to_i16(-1.0),
            i16::MIN,
            "-1.0 maps to the negative full scale"
        );
        assert_eq!(to_i16(2.0), i16::MAX, "out of range clamps high");
        assert_eq!(to_i16(-2.0), i16::MIN, "out of range clamps low");
        assert_eq!(to_i16(0.5), 16_384, "a mid value rounds to nearest");
    }

    #[test]
    fn converts_f32_to_u16_by_rounding_and_clamping() {
        assert_eq!(to_u16(0.0), 32_768, "silence is the unsigned origin");
        assert_eq!(to_u16(1.0), u16::MAX, "+1.0 clamps to full scale");
        assert_eq!(to_u16(-1.0), 0, "-1.0 maps to zero");
        assert_eq!(to_u16(2.0), u16::MAX, "out of range clamps high");
        assert_eq!(to_u16(-2.0), 0, "out of range clamps low");
        assert_eq!(to_u16(0.5), 49_152, "a mid value rounds to nearest");
    }

    #[test]
    fn commands_reach_the_transport() {
        let mut player = player(&[0.1; 96_000], 1);

        apply_command(&mut player, Command::Play);
        assert!(player.transport().is_playing(), "play starts the transport");

        let mut out = [0.0; 2];
        player.pull(&mut out);
        assert_eq!(player.transport().position_frames(), 2);

        apply_command(&mut player, Command::Pause);
        assert!(
            !player.transport().is_playing(),
            "pause stops without moving"
        );
        assert_eq!(player.transport().position_frames(), 2);

        apply_command(&mut player, Command::Toggle);
        assert!(player.transport().is_playing(), "toggle resumes");
        apply_command(&mut player, Command::Toggle);
        assert!(!player.transport().is_playing(), "toggle pauses");

        apply_command(&mut player, Command::SeekFrames(RATE as usize));
        assert_eq!(
            player.transport().position_frames(),
            48_000,
            "seek lands one second in"
        );

        apply_command(&mut player, Command::Play);
        player.pull(&mut out);
        apply_command(&mut player, Command::Stop);
        assert_eq!(
            player.transport().position_frames(),
            48_000,
            "the first stop returns to the point play started"
        );
        assert!(!player.transport().is_playing());
        apply_command(&mut player, Command::Stop);
        assert_eq!(
            player.transport().position_frames(),
            0,
            "the second stop goes to zero"
        );
    }

    #[test]
    fn render_pulls_and_maps_for_a_stereo_device() {
        let mut player = player(&[0.5, -0.5, 0.25, -0.25], 1);
        player.transport_mut().play();
        let shared = Mutex::new(player);
        let mut scratch = [0.0; 16];
        let mut dst = [9.0; 4]; // two stereo frames

        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_UNITY,
            &AtomicU32::new(0),
        );

        assert_eq!(
            dst,
            [0.5, 0.5, -0.5, -0.5],
            "mono is duplicated across the stereo buffer"
        );
        assert_eq!(
            shared.lock().unwrap().transport().position_frames(),
            2,
            "pulling advanced the transport by the mapped frames"
        );
    }

    #[test]
    fn render_writes_silence_when_the_take_is_paused() {
        let player = player(&[1.0, 1.0, 1.0, 1.0], 1);
        let shared = Mutex::new(player);
        let mut scratch = [0.0; 16];
        let mut dst = [9.0; 4];

        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_UNITY,
            &AtomicU32::new(0),
        );

        assert_eq!(dst, [0.0; 4], "a paused take renders silence");
        assert_eq!(shared.lock().unwrap().transport().position_frames(), 0);
    }

    #[test]
    fn render_finishes_the_take_inside_the_callback() {
        let mut player = player(&[0.1, 0.2, 0.3], 1);
        player.transport_mut().play();
        let shared = Mutex::new(player);
        let mut scratch = [0.0; 16];
        let mut dst = [9.0; 8]; // four stereo frames, take has three mono

        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_UNITY,
            &AtomicU32::new(0),
        );

        assert_eq!(
            dst,
            [0.1, 0.1, 0.2, 0.2, 0.3, 0.3, 0.0, 0.0],
            "the remaining frames play, then the rest of the buffer is silence"
        );
        let player = shared.lock().unwrap();
        assert_eq!(
            player.transport().position_frames(),
            3,
            "the position is pinned at the end"
        );
        assert!(player.transport().is_finished());
        assert!(
            !player.transport().is_playing(),
            "playback stops at the end"
        );
    }

    #[test]
    fn render_recovers_from_a_poisoned_lock() {
        let mut player = player(&[0.5, -0.5], 1);
        player.transport_mut().play();
        let shared = Mutex::new(player);

        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = shared.lock().unwrap();
            panic!("poison the lock on purpose");
        }));
        assert!(poisoned.is_err());
        assert!(shared.lock().is_err(), "the mutex is now poisoned");

        let mut scratch = [0.0; 16];
        let mut dst = [9.0; 4];
        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_UNITY,
            &AtomicU32::new(0),
        );

        assert_eq!(
            dst,
            [0.5, 0.5, -0.5, -0.5],
            "a poisoned lock must not mute playback"
        );
    }

    #[test]
    fn render_applies_the_monitor_gain_without_pausing() {
        let mut player = player(&[0.5, -0.5, 0.25, -0.25], 1);
        player.transport_mut().play();
        let shared = Mutex::new(player);
        let mut scratch = [0.0; 16];
        let mut dst = [9.0; 4];

        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_MUTED,
            &AtomicU32::new(0),
        );

        assert_eq!(dst, [0.0; 4], "a mute writes silence");
        assert_eq!(
            shared.lock().unwrap().transport().position_frames(),
            2,
            "muting scales the output but playback keeps advancing (EDT-17)"
        );
    }

    #[test]
    fn the_monitor_gain_is_unity_or_zero() {
        assert_eq!(monitor_gain(false), MONITOR_UNITY);
        assert_eq!(monitor_gain(true), MONITOR_MUTED);
        assert_eq!(monitor_gain(true).to_bits(), 0.0f32.to_bits());
    }

    #[test]
    fn render_publishes_the_block_peak_for_the_output_meter() {
        let mut player = player(&[0.5, -0.75, 0.25, -0.25], 1);
        player.transport_mut().play();
        let shared = Mutex::new(player);
        let peak = AtomicU32::new(0);
        let mut scratch = [0.0; 16];
        let mut dst = [9.0; 4];

        render_into(&shared, &mut scratch, &mut dst, 1, 2, MONITOR_UNITY, &peak);

        assert_eq!(
            f32::from_bits(peak.swap(0, Ordering::Relaxed)),
            0.75,
            "the meter reports the loudest written sample"
        );
        assert_eq!(
            f32::from_bits(peak.swap(0, Ordering::Relaxed)),
            0.0,
            "reading the peak clears it, like the input meter"
        );
    }

    #[test]
    fn sync_refreshes_the_shared_player_from_the_project() {
        let mut project = Project::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![1.0, 2.0, 3.0, 4.0],
        });
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(3);
        let shared = Mutex::new(player);

        assert!(
            !sync_player(&shared, &project, RATE, MIN_PLAYBACK_RATE),
            "an unchanged project settles"
        );

        project.push(Edit::Delete {
            range: Range::new(0, 2),
        });
        assert!(
            sync_player(&shared, &project, RATE, MIN_PLAYBACK_RATE),
            "an edit refreshes the cache"
        );
        {
            let player = shared.lock().unwrap();
            assert_eq!(player.preview().frames(), 2, "the take is re-rendered");
            assert_eq!(
                player.transport().position_frames(),
                2,
                "the position is kept and clamped to the shorter take"
            );
        }

        let mut scratch = [0.0; 16];
        let mut dst = [0.0; 4];
        shared.lock().unwrap().transport_mut().play();
        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_UNITY,
            &AtomicU32::new(0),
        );
        assert_eq!(
            dst,
            [3.0, 3.0, 4.0, 4.0],
            "the callback plays the refreshed samples"
        );
    }

    #[test]
    fn output_adopt_refreshes_the_shared_player() {
        let mut project = Project::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![1.0, 2.0, 3.0, 4.0],
        });
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(3);
        let shared = Mutex::new(player);

        let same = Arc::clone(shared.lock().unwrap().preview().wav());
        assert!(
            !adopt_player(&shared, &project, same, RATE, MIN_PLAYBACK_RATE),
            "adopting the same render settles"
        );

        project.push(Edit::Delete {
            range: Range::new(0, 2),
        });
        // Deliberately unlike `project.render()`: keeping these proves no render happened.
        let marked = Arc::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![7.0, 8.0],
        });
        assert!(
            adopt_player(&shared, &project, marked, RATE, MIN_PLAYBACK_RATE),
            "a different render refreshes the cache"
        );
        {
            let player = shared.lock().unwrap();
            assert_eq!(
                player.preview().samples(),
                [7.0, 8.0],
                "the adopted samples are kept, not re-rendered"
            );
            assert_eq!(player.preview().frames(), 2);
            assert_eq!(
                player.transport().position_frames(),
                2,
                "the position is kept and clamped to the shorter take"
            );
        }

        let mut scratch = [0.0; 16];
        let mut dst = [0.0; 4];
        shared.lock().unwrap().transport_mut().play();
        render_into(
            &shared,
            &mut scratch,
            &mut dst,
            1,
            2,
            MONITOR_UNITY,
            &AtomicU32::new(0),
        );
        assert_eq!(
            dst,
            [7.0, 7.0, 8.0, 8.0],
            "the callback plays the adopted samples"
        );
    }

    #[test]
    fn resample_wav_adapts_rate_and_preserves_duration() {
        let take = Arc::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: (0..4_800).map(|i| (i as f32 * 0.02).sin() * 0.5).collect(),
        });

        let same = resample_wav(&take, 48_000);
        assert!(
            Arc::ptr_eq(&take, &same),
            "matching rate is a zero-copy clone"
        );

        let at_44k = resample_wav(&take, 44_100);
        assert_eq!(at_44k.sample_rate, 44_100);
        assert_eq!(at_44k.channels, 1);
        assert_eq!(at_44k.frames(), 4_410, "0.1 s at 44.1 kHz");
        assert!(at_44k.samples.iter().all(|s| s.is_finite()));
        assert!((at_44k.duration_secs() - take.duration_secs()).abs() < 1e-4);
    }

    #[test]
    fn seek_secs_maps_through_the_playback_rate() {
        // One second of take is `take_rate` take frames whatever the speed, and negative
        // or NaN seconds clamp to the start like `Transport::seek_secs`.
        assert_eq!(take_frame_for_secs(1.0, RATE), RATE as usize);
        assert_eq!(take_frame_for_secs(-5.0, RATE), 0);
        assert_eq!(take_frame_for_secs(f64::NAN, RATE), 0);
        assert_eq!(take_frame_for_secs(f64::INFINITY, RATE), usize::MAX);

        // At 2× the playback buffer is half as long, so 1 s of take is half the buffer
        // index, and the mapping back is the take's own 1 s again.
        let take_frame = take_frame_for_secs(1.0, RATE);
        let device_frame = take_to_device_frame(take_frame, RATE, RATE, 2.0);
        assert_eq!(
            device_frame,
            RATE as usize / 2,
            "1 s of take is half the buffer index at 2×"
        );
        assert_eq!(
            device_to_take_frame(device_frame, RATE, RATE, 2.0),
            RATE as usize,
            "and maps back to the take's own 1 s"
        );

        // The same mapping across a device rate change (48 kHz take on 44.1 kHz output).
        assert_eq!(
            take_to_device_frame(RATE as usize, RATE, 44_100, 2.0),
            22_050
        );
        assert_eq!(
            device_to_take_frame(22_050, RATE, 44_100, 2.0),
            RATE as usize
        );

        // Through the shared player: the transport holds the buffer frame, and the take
        // frame the UI reads is unchanged by the speed.
        let mut player = player(&[0.25; RATE as usize * 2], 1);
        apply_command(&mut player, Command::SeekFrames(device_frame));
        assert_eq!(
            player.transport().position_frames(),
            RATE as usize / 2,
            "the seek moves the transport to the buffer frame for 1 s"
        );
        assert_eq!(
            device_to_take_frame(player.transport().position_frames(), RATE, RATE, 2.0),
            RATE as usize,
            "a 1 s seek lands on take frame 48 000 at 2×"
        );
    }

    #[test]
    fn resampled_sync_and_adopt_keep_cache_settled_and_frame_mapping_roundtrips() {
        let device_rate = 44_100;
        let project = Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.25; 4_800],
        });
        let mut player = Player::new(&project);
        let initial = resample_wav(player.preview().wav(), device_rate);
        player.install_resampled(initial, 48_000, device_rate);
        let shared = Mutex::new(player);

        assert!(
            !sync_player(&shared, &project, device_rate, MIN_PLAYBACK_RATE),
            "cache key tracks the project rate, not the resampled playback rate"
        );
        assert_eq!(shared.lock().unwrap().preview().frames(), 4_410);

        let rendered = Arc::new(project.render());
        assert!(adopt_player(
            &shared,
            &project,
            Arc::clone(&rendered),
            device_rate,
            MIN_PLAYBACK_RATE
        ));
        assert!(
            !adopt_player(&shared, &project, rendered, device_rate, MIN_PLAYBACK_RATE),
            "re-adopting the same unresampled Arc is a no-op"
        );

        let dev_frame = scale_frame(2_400, 48_000, device_rate);
        assert_eq!(dev_frame, 2_205);
        assert_eq!(scale_frame(dev_frame, device_rate, 48_000), 2_400);
    }

    #[test]
    fn installing_a_playback_rate_maps_position_and_loop() {
        // A 48 kHz ramp so every take frame is distinguishable after the stretch.
        let samples: Vec<f32> = (0..4_800).map(|index| index as f32 / 4_800.0).collect();
        let project = Project::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples,
        });
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(2_400);
        player.transport_mut().set_loop_range(Some((1_200, 3_600)));
        player.transport_mut().play();
        let source = Arc::clone(player.source_wav());
        let source_ptr = Arc::as_ptr(&source) as usize;
        let shared = Mutex::new(player);
        let generation = AtomicU64::new(1);
        let installed = AtomicU32::new(0);

        // 2× halves the buffer: the 0.1 s take becomes 2 400 frames.
        let at_2x = prepare_playback_wav(&source, RATE, 2.0);
        assert!(
            install_rate_blocking_if_current(
                &shared,
                at_2x,
                source_ptr,
                RATE,
                RATE,
                1.0,
                2.0,
                &generation,
                1,
                &installed,
            ),
            "the install lands on the current source and generation"
        );
        assert_eq!(
            f32::from_bits(installed.load(Ordering::Acquire)),
            2.0,
            "the install publishes its rate together with the buffer"
        );
        {
            let player = shared.lock().unwrap();
            assert_eq!(player.preview().frames(), 2_400, "2× halves the buffer");
            assert_eq!(
                player.transport().position_frames(),
                1_200,
                "0.05 s of take is half the buffer at 2×"
            );
            assert_eq!(
                player.transport().loop_range(),
                Some((600, 1_800)),
                "the loop maps through the new rate"
            );
            assert!(player.transport().is_playing(), "the install never pauses");
        }

        // Back to real time: the mappings come back to the take's own frames.
        let at_1x = prepare_playback_wav(&source, RATE, 1.0);
        assert!(install_rate_blocking_if_current(
            &shared,
            at_1x,
            source_ptr,
            RATE,
            RATE,
            2.0,
            1.0,
            &generation,
            1,
            &installed,
        ));
        {
            let player = shared.lock().unwrap();
            assert_eq!(player.preview().frames(), 4_800, "1× is the whole take");
            assert_eq!(player.transport().position_frames(), 2_400);
            assert_eq!(player.transport().loop_range(), Some((1_200, 3_600)));
            assert!(player.transport().is_playing());
        }
        assert_eq!(f32::from_bits(installed.load(Ordering::Acquire)), 1.0);
    }

    #[test]
    fn a_stale_rate_job_does_not_install_over_a_new_render() {
        // A 48 kHz ramp so every take frame is distinguishable after the stretch.
        let samples: Vec<f32> = (0..4_800).map(|index| index as f32 / 4_800.0).collect();
        let project = Project::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples,
        });
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(2_400);
        player.transport_mut().set_loop_range(Some((1_200, 3_600)));
        let source = Arc::clone(player.source_wav());
        let source_ptr = Arc::as_ptr(&source) as usize;
        let shared = Mutex::new(player);
        let generation = AtomicU64::new(1);
        let installed = AtomicU32::new(0);

        // The buffer was built from a source the player no longer holds: `adopt`/`sync`
        // installed a new render while the worker stretched, so its pointer is stale.
        let superseded_source = Arc::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![0.5; 4_800],
        });
        let stale_wav = prepare_playback_wav(&superseded_source, RATE, 2.0);
        assert!(
            !install_rate_blocking_if_current(
                &shared,
                stale_wav,
                Arc::as_ptr(&superseded_source) as usize,
                RATE,
                RATE,
                1.0,
                2.0,
                &generation,
                1,
                &installed,
            ),
            "a buffer built from a superseded source is discarded"
        );
        {
            let player = shared.lock().unwrap();
            assert_eq!(
                player.preview().frames(),
                4_800,
                "the player keeps its current render"
            );
            assert_eq!(
                player.transport().position_frames(),
                2_400,
                "the position is untouched by a discarded install"
            );
            assert_eq!(
                player.transport().loop_range(),
                Some((1_200, 3_600)),
                "the loop is untouched by a discarded install"
            );
            assert!(
                !player.transport().is_playing(),
                "the play state is untouched"
            );
        }
        assert_eq!(
            installed.load(Ordering::Acquire),
            0,
            "a discarded source publishes no rate"
        );

        // A generation the UI has already bumped past is discarded the same way.
        let current_wav = prepare_playback_wav(&source, RATE, 2.0);
        assert!(
            !install_rate_blocking_if_current(
                &shared,
                current_wav,
                source_ptr,
                RATE,
                RATE,
                1.0,
                2.0,
                &generation,
                0,
                &installed,
            ),
            "a superseded generation is discarded"
        );
        assert_eq!(
            shared.lock().unwrap().preview().frames(),
            4_800,
            "a superseded generation leaves the buffer alone"
        );
        assert_eq!(
            installed.load(Ordering::Acquire),
            0,
            "a discarded generation publishes no rate"
        );

        // The right source and generation installs.
        let current_wav = prepare_playback_wav(&source, RATE, 2.0);
        assert!(install_rate_blocking_if_current(
            &shared,
            current_wav,
            source_ptr,
            RATE,
            RATE,
            1.0,
            2.0,
            &generation,
            1,
            &installed,
        ));
        {
            let player = shared.lock().unwrap();
            assert_eq!(player.preview().frames(), 2_400, "2× halves the buffer");
            assert_eq!(
                player.transport().position_frames(),
                1_200,
                "the position maps through the new rate"
            );
            assert_eq!(
                player.transport().loop_range(),
                Some((600, 1_800)),
                "the loop maps through the new rate"
            );
        }
        assert_eq!(
            f32::from_bits(installed.load(Ordering::Acquire)),
            2.0,
            "the install publishes its rate"
        );
    }

    #[test]
    fn spawn_rate_job_returns_before_the_stretch_finishes() {
        // Two seconds at 48 kHz: long enough that a main-thread stretch is measurable.
        let samples: Vec<f32> = (0..RATE as usize * 2)
            .map(|index| (index as f32 * 0.01).sin() * 0.5)
            .collect();
        let project = Project::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples,
        });
        let player = Player::new(&project);
        let source = Arc::clone(player.source_wav());
        let shared = Arc::new(Mutex::new(player));
        let generation = Arc::new(AtomicU64::new(0));
        let installed = Arc::new(AtomicU32::new(0));
        let rate_aborted = Arc::new(AtomicU64::new(0));

        let started = std::time::Instant::now();
        let handle = spawn_rate_job(
            Arc::clone(&shared),
            source,
            RATE,
            RATE,
            1.0,
            2.0,
            Arc::clone(&generation),
            0,
            Arc::clone(&installed),
            rate_aborted,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "the caller must not be stretched on: {elapsed:?}"
        );

        handle.join().expect("the rate job finishes");
        assert_eq!(
            f32::from_bits(installed.load(Ordering::Acquire)),
            2.0,
            "the finished job publishes the installed rate"
        );
        assert_eq!(
            shared.lock().unwrap().preview().frames(),
            RATE as usize,
            "2× halves the playback buffer"
        );
    }

    #[test]
    fn a_stale_rate_job_retries_against_the_new_source() {
        // A 48 kHz ramp the player actually holds.
        let samples: Vec<f32> = (0..4_800).map(|index| index as f32 / 4_800.0).collect();
        let project = Project::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples,
        });
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(2_400);
        player.transport_mut().play();
        let shared = Arc::new(Mutex::new(player));
        let generation = Arc::new(AtomicU64::new(1));
        let installed = Arc::new(AtomicU32::new(0));
        let aborted = Arc::new(AtomicU64::new(0));

        // The job is handed a render the player no longer holds, as when `adopt`/`sync`
        // installed a new render while the worker stretched: the first install is discarded.
        let superseded = Arc::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![0.5; 9_600],
        });

        spawn_rate_job(
            Arc::clone(&shared),
            superseded,
            RATE,
            RATE,
            1.0,
            2.0,
            Arc::clone(&generation),
            1,
            Arc::clone(&installed),
            Arc::clone(&aborted),
        )
        .join()
        .expect("the rate job finishes");

        {
            let player = shared.lock().unwrap();
            let current_frames = player.source_wav().frames();
            assert_eq!(
                player.preview().frames(),
                current_frames / 2,
                "2× halves the player's own current source, not the stale one"
            );
            assert_eq!(
                player.transport().position_frames(),
                1_200,
                "0.05 s of take is half the buffer at 2×"
            );
            assert!(player.transport().is_playing(), "the retry never pauses");
        }
        assert_eq!(
            f32::from_bits(installed.load(Ordering::Acquire)),
            2.0,
            "the retry publishes its rate"
        );
        assert_eq!(
            aborted.load(Ordering::Acquire),
            0,
            "a retry that installs records no abort"
        );

        // A generation the UI has already bumped past still installs nothing at all.
        let stale = Arc::new(Wav {
            sample_rate: RATE,
            channels: 1,
            samples: vec![0.5; 9_600],
        });
        let frames_before = shared.lock().unwrap().preview().frames();
        spawn_rate_job(
            Arc::clone(&shared),
            stale,
            RATE,
            RATE,
            2.0,
            1.0,
            Arc::clone(&generation),
            0,
            Arc::clone(&installed),
            Arc::clone(&aborted),
        )
        .join()
        .expect("the stale job finishes");
        {
            let player = shared.lock().unwrap();
            assert_eq!(
                player.preview().frames(),
                frames_before,
                "a mismatched generation installs nothing"
            );
        }
        assert_eq!(
            f32::from_bits(installed.load(Ordering::Acquire)),
            2.0,
            "a mismatched generation publishes no new rate"
        );
        assert_eq!(
            aborted.load(Ordering::Acquire),
            0,
            "a mismatched generation records no abort"
        );
    }

    #[test]
    fn sort_output_devices_puts_default_first_then_alphabetical() {
        let mut devices = vec![
            OutputDeviceInfo {
                id: "wasapi:3".into(),
                name: "Speakers (USB DAC)".into(),
                is_default: false,
                default_sample_rate: Some(48_000),
            },
            OutputDeviceInfo {
                id: "wasapi:1".into(),
                name: "headphones".into(),
                is_default: false,
                default_sample_rate: Some(44_100),
            },
            OutputDeviceInfo {
                id: "wasapi:2".into(),
                name: "Studio Monitor".into(),
                is_default: true,
                default_sample_rate: Some(48_000),
            },
        ];
        sort_output_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Studio Monitor", "headphones", "Speakers (USB DAC)"]
        );
    }
}

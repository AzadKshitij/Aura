//! Microphone capture into a mono `f32` stream (REC-01, REC-07).
//!
//! [`Recorder`] opens the default input device through `cpal`, negotiates a
//! supported configuration, downmixes every input frame to one mono sample and
//! buffers the result for [`Recorder::poll`]. Capture runs on the device's
//! audio thread; the UI drains at its own pace.
//!
//! # Downmix and phase cancellation
//!
//! Every frame is averaged across its input channels:
//! `mono = (c0 + c1 + ... + cn) / n`. Averaging keeps a centred voice at full
//! level on any channel layout and works for mono, stereo and multichannel
//! arrays alike. The caveat: a signal that is equal and opposite across
//! channels (a phase-inverted pair, or some stereo wideners) cancels to
//! silence. Recording one channel alone would avoid that but would lose a
//! source that only appears in the other channel; the average is the safer
//! default for a single microphone in v1.
//!
//! # Threading, allocation and drops
//!
//! The callback downmixes straight into a wait-free SPSC ring buffer (`rtrb`).
//! It takes no lock, allocates nothing (the ring, the pending-sample buffer and
//! the meter are allocated before the stream starts) and cannot panic. Every
//! frame that never reaches the ring is counted by [`Recorder::dropped_frames`],
//! and frames still withheld because a callback ended mid-frame are kept and
//! completed by the next callback.
//!
//! [`Recorder::poll`] copies available samples out of the consumer half into a
//! scratch buffer allocated once at construction and passes that contiguous
//! slice to the caller's sink. A slow sink delays polling without blocking
//! capture.
//!
//! The ring holds ten seconds of mono audio. If the UI stops polling for
//! longer than that, new frames are refused and counted as dropped rather than
//! overwriting audio the caller has not read; the newest audio is the audio a
//! live meter and a running take want, and the loss stays visible.
//!
//! # Metering
//!
//! [`Recorder::level`] is lock-free: the callback publishes one peak and one
//! RMS per device buffer through atomics. The peak is a peak-hold that resets
//! when read (so a 30 fps UI sees the loudest sample since its previous frame);
//! RMS is the most recent callback block. Neither value is clamped, so a hot
//! input can report a peak above `1.0`.

#![forbid(unsafe_code)]

mod meter;

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, DeviceId, FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    SupportedStreamConfig,
};
use rtrb::{Consumer, Producer, RingBuffer};
use thiserror::Error;

pub use crate::meter::Level;
use crate::meter::Meter;

/// Seconds of mono audio the shared ring holds while the UI does not poll.
const RING_SECONDS: usize = 10;

/// How long the backend may take to build the input stream.
const STREAM_TIMEOUT: Duration = Duration::from_millis(1_000);

/// Everything that can go wrong opening, running or stopping the input device.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RecordError {
    /// The host reports no default input device.
    #[error("no audio input device is available")]
    NoInputDevice,
    /// Input devices could not be enumerated from the host.
    #[error("could not list audio input devices: {0}")]
    InputDevices(#[source] cpal::Error),
    /// The explicitly requested input device is no longer connected or invalid.
    #[error("the selected input device is no longer available ({id})")]
    DeviceNotFound {
        /// Stable device identifier that could not be resolved.
        id: String,
    },
    /// The device name could not be read.
    #[error("could not read the input device description: {0}")]
    DeviceDescription(#[source] cpal::Error),
    /// The device's default input configuration could not be queried.
    #[error("could not query the input device's default format: {0}")]
    DefaultConfig(#[source] cpal::Error),
    /// The device's supported input configurations could not be queried.
    #[error("could not query the input device's formats: {0}")]
    SupportedConfigs(#[source] cpal::Error),
    /// The device offers no configuration this backend can capture, either
    /// because the sample format is not wired up or because the channel count
    /// is unusable.
    #[error(
        "the input device has no configuration this backend can capture \
         (device format: {sample_format})"
    )]
    UnsupportedFormat {
        /// The input format the device reported as its default.
        sample_format: SampleFormat,
    },
    /// The input stream could not be built.
    #[error("could not build the input stream: {0}")]
    BuildStream(#[source] cpal::Error),
    /// The input stream could not be started.
    #[error("could not start the input stream: {0}")]
    StartStream(#[source] cpal::Error),
    /// The input stream could not be stopped.
    #[error("could not stop the input stream: {0}")]
    StopStream(#[source] cpal::Error),
}

/// A supported range in the form configuration selection works on.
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

/// The configuration negotiated between the recorder and the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NegotiatedConfig {
    sample_rate: u32,
    channels: u16,
    sample_format: SampleFormat,
}

/// Rank the formats this backend can capture, best first. `None` means the
/// device's format is not wired up.
///
/// `f32` needs no conversion and is what Windows shared-mode capture usually
/// delivers; `i16` is the common native microphone format; `i32` and `u16`
/// cover the remaining shared-mode cases.
fn format_priority(format: SampleFormat) -> Option<u8> {
    match format {
        SampleFormat::F32 => Some(0),
        SampleFormat::I16 => Some(1),
        SampleFormat::I32 => Some(2),
        SampleFormat::U16 => Some(3),
        _ => None,
    }
}

/// Choose the best capturable range for `default_rate`.
///
/// Preference order, compared per range:
/// 1. the device's default rate (otherwise the range's nearest end),
/// 2. fewer channels, which avoids a needless downmix and its phase risk,
/// 3. a higher-ranked sample format.
///
/// Ties keep the first range in device order, so the choice is deterministic.
/// `None` means no range uses a format this backend can capture.
fn select_config(ranges: &[ConfigRange], default_rate: u32) -> Option<NegotiatedConfig> {
    let mut best: Option<((u8, u16, u8), NegotiatedConfig)> = None;

    for range in ranges {
        let Some(priority) = format_priority(range.sample_format) else {
            continue;
        };
        if range.channels == 0 || range.min_rate == 0 || range.max_rate < range.min_rate {
            continue;
        }

        let rate = default_rate.clamp(range.min_rate, range.max_rate);
        let key = (
            u8::from(rate != default_rate),
            range.channels.abs_diff(1),
            priority,
        );
        let better = best.is_none_or(|(best_key, _)| key < best_key);
        if better {
            best = Some((
                key,
                NegotiatedConfig {
                    sample_rate: rate,
                    channels: range.channels,
                    sample_format: range.sample_format,
                },
            ));
        }
    }

    best.map(|(_, config)| config)
}

/// Pick the configuration to open: the device default when this backend can
/// capture its format, otherwise the best capturable range at that rate.
fn negotiate(
    default: &SupportedStreamConfig,
    ranges: &[ConfigRange],
) -> Result<NegotiatedConfig, RecordError> {
    let default_rate = default.sample_rate();
    if default.channels() > 0 && format_priority(default.sample_format()).is_some() {
        return Ok(NegotiatedConfig {
            sample_rate: default_rate,
            channels: default.channels(),
            sample_format: default.sample_format(),
        });
    }
    select_config(ranges, default_rate).ok_or(RecordError::UnsupportedFormat {
        sample_format: default.sample_format(),
    })
}

/// State shared between the capture callback and the [`Recorder`] handle.
struct Shared {
    /// Peak/RMS published by the callback.
    meter: Meter,
    /// Mono frames the device delivered, including frames later dropped.
    captured_frames: AtomicU64,
    /// Frames that never reached the ring (ring full).
    dropped_frames: AtomicU64,
    /// Whether the stream is playing.
    running: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            meter: Meter::new(),
            captured_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            running: AtomicBool::new(false),
        }
    }
}

/// Per-block statistics: what the callback managed to deliver and the level of
/// everything it downmixed.
#[derive(Debug, Clone, Copy)]
struct BlockStats {
    /// Frames accepted by the ring.
    frames: usize,
    /// Frames refused because the ring was full.
    dropped: usize,
    /// Largest absolute mono sample this block.
    peak: f32,
    /// Sum of squared mono samples, in `f64` to keep long blocks precise.
    sum_squares: f64,
}

impl BlockStats {
    fn new() -> Self {
        Self {
            frames: 0,
            dropped: 0,
            peak: 0.0,
            sum_squares: 0.0,
        }
    }

    /// Downmix one frame, record its level and append its mono average.
    fn push_frame<T: Sample>(&mut self, frame: &[T], producer: &mut Producer<f32>)
    where
        f32: FromSample<T>,
    {
        if frame.is_empty() {
            return;
        }
        let mut sum = 0.0_f32;
        for &sample in frame {
            sum += f32::from_sample(sample);
        }
        let mono = sum / frame.len() as f32;
        self.peak = self.peak.max(mono.abs());
        self.sum_squares += f64::from(mono) * f64::from(mono);
        if producer.push(mono).is_ok() {
            self.frames += 1;
        } else {
            self.dropped += 1;
        }
    }

    /// Level over every frame this block produced, kept or dropped.
    fn level(&self) -> Level {
        let frames = self.frames + self.dropped;
        Level {
            peak: self.peak,
            rms: if frames == 0 {
                0.0
            } else {
                (self.sum_squares / frames as f64).sqrt() as f32
            },
        }
    }
}

/// Downmix `data` (interleaved, `channels` samples per frame) into `producer`.
///
/// `pending` must have capacity for `channels` samples: it carries the tail of
/// a frame that ended in a previous callback, so nothing is lost when the
/// device divides a frame across two buffers. Both `pending` and the ring are
/// allocated by the caller, so this never allocates.
fn downmix_into<T>(
    data: &[T],
    channels: usize,
    pending: &mut Vec<f32>,
    producer: &mut Producer<f32>,
) -> BlockStats
where
    T: Sample,
    f32: FromSample<T>,
{
    let mut stats = BlockStats::new();
    if channels == 0 {
        return stats;
    }

    let mut start = 0;
    if !pending.is_empty() {
        let take = (channels - pending.len()).min(data.len());
        for &sample in &data[..take] {
            pending.push(f32::from_sample(sample));
        }
        start = take;
        if pending.len() < channels {
            return stats;
        }
        stats.push_frame::<f32>(pending.as_slice(), producer);
        pending.clear();
    }

    let rest = &data[start..];
    let usable = rest.len() / channels * channels;
    let mut offset = 0;
    while offset < usable {
        stats.push_frame(&rest[offset..offset + channels], producer);
        offset += channels;
    }
    for &sample in &rest[usable..] {
        pending.push(f32::from_sample(sample));
    }

    stats
}

/// The device callback: downmix one buffer and publish it to the ring and
/// shared counters. Lock-free and allocation-free.
fn capture_block<T>(
    shared: &Shared,
    producer: &mut Producer<f32>,
    data: &[T],
    channels: usize,
    pending: &mut Vec<f32>,
) where
    T: Sample,
    f32: FromSample<T>,
{
    if channels == 0 {
        return;
    }

    let stats = downmix_into(data, channels, pending, producer);
    let produced = stats.frames + stats.dropped;
    shared
        .captured_frames
        .fetch_add(produced as u64, Ordering::Relaxed);
    shared
        .dropped_frames
        .fetch_add(stats.dropped as u64, Ordering::Relaxed);
    if produced > 0 {
        shared.meter.observe(stats.level());
    }
}

/// Copy everything captured since the last call into `scratch` and hand it to
/// `sink`.
///
/// `scratch` is the recorder's preallocated buffer, so the copy allocates
/// nothing. Because the ring is wait-free SPSC, draining and running `sink`
/// never blocks capture.
fn drain_consumer(
    consumer: &mut Consumer<f32>,
    scratch: &mut [f32],
    sink: &mut impl FnMut(&[f32]),
) -> usize {
    let available = consumer.slots().min(scratch.len());
    if available == 0 {
        return 0;
    }
    let Ok(chunk) = consumer.read_chunk(available) else {
        return 0;
    };
    let (first, second) = chunk.as_slices();
    let first_len = first.len();
    let total = first_len + second.len();
    scratch[..first_len].copy_from_slice(first);
    scratch[first_len..total].copy_from_slice(second);
    chunk.commit_all();
    sink(&scratch[..total]);
    total
}

/// Build a cpal input stream that feeds `producer` and `shared`.
///
/// The callback allocates nothing: `pending` is allocated here, once, with room
/// for a whole frame, and the ring is preallocated before the stream starts.
fn build_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: Arc<Shared>,
    mut producer: Producer<f32>,
    channels: usize,
) -> Result<cpal::Stream, RecordError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut pending = Vec::with_capacity(channels.max(1));
    let error_shared = Arc::clone(&shared);
    let error_callback = move |error: cpal::Error| {
        // A stream error stops delivery even though the handle still exists;
        // reporting stopped keeps `is_running` honest.
        error_shared.running.store(false, Ordering::Release);
        eprintln!("aura-record: input stream error: {error}");
    };

    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                capture_block(&shared, &mut producer, data, channels, &mut pending);
            },
            error_callback,
            Some(STREAM_TIMEOUT),
        )
        .map_err(RecordError::BuildStream)
}

/// Summary of one available audio input device (REC-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDeviceInfo {
    /// Stable identifier from `cpal::Device::id()`, suitable for saving in settings.
    pub id: String,
    /// Human-readable device name shown in the input picker.
    pub name: String,
    /// Default input sample rate reported by the device, if available.
    pub default_sample_rate: Option<u32>,
    /// Whether this device is currently the OS default input device.
    pub is_default: bool,
}

/// List all available input devices, default device first and the rest sorted by name (REC-01).
pub fn list_input_devices() -> Result<Vec<InputDeviceInfo>, RecordError> {
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());

    let mut devices = Vec::new();
    for device in host.input_devices().map_err(RecordError::InputDevices)? {
        let Ok(id) = device.id().map(|id| id.to_string()) else {
            continue;
        };
        let Ok(description) = device.description() else {
            continue;
        };
        let default_sample_rate = device
            .default_input_config()
            .ok()
            .map(|config| config.sample_rate());
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(InputDeviceInfo {
            id,
            name: description.name().to_owned(),
            default_sample_rate,
            is_default,
        });
    }
    sort_devices(&mut devices);
    Ok(devices)
}

/// Deterministic ordering for the input picker: OS default first, then case-insensitive name,
/// then stable ID as tiebreaker.
fn sort_devices(devices: &mut [InputDeviceInfo]) {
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

/// A live microphone capture stream producing mono `f32` frames.
///
/// [`Recorder::new`] opens the default input device (or [`Recorder::open_device`]
/// opens a specific device by ID), negotiates a supported configuration and starts
/// the stream. Frames accumulate in a fixed ring until [`Recorder::poll`] drains
/// them; [`Recorder::level`] reads the meter without touching the ring. Dropping
/// the recorder stops the stream.
pub struct Recorder {
    stream: cpal::Stream,
    shared: Arc<Shared>,
    consumer: Consumer<f32>,
    /// Preallocated drain buffer, at least as large as the ring.
    scratch: Vec<f32>,
    device_id: Option<String>,
    device_name: String,
    sample_rate: u32,
    input_channels: u16,
}

impl Recorder {
    /// Open the default input device and start capturing.
    ///
    /// The device default configuration is used when this backend can capture
    /// its sample format. Otherwise the supported formats are scanned for one
    /// at the device's default rate (then any rate), preferring fewer channels
    /// and `f32`. Only 32-bit float, 16-bit signed, 32-bit signed and 16-bit
    /// unsigned input are wired up in v1.
    pub fn new() -> Result<Self, RecordError> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or(RecordError::NoInputDevice)?;
        Self::from_device(device)
    }

    /// Open a specific input device by the [`InputDeviceInfo::id`] returned from
    /// [`list_input_devices`] (REC-01).
    pub fn open_device(device_id: &str) -> Result<Self, RecordError> {
        let host = cpal::default_host();
        let parsed = DeviceId::from_str(device_id).map_err(|_| RecordError::DeviceNotFound {
            id: device_id.to_owned(),
        })?;
        let device = host
            .device_by_id(&parsed)
            .ok_or_else(|| RecordError::DeviceNotFound {
                id: device_id.to_owned(),
            })?;
        Self::from_device(device)
    }

    fn from_device(device: cpal::Device) -> Result<Self, RecordError> {
        let device_id = device.id().ok().map(|id| id.to_string());
        let device_name = device
            .description()
            .map_err(RecordError::DeviceDescription)?
            .name()
            .to_owned();

        let default = device
            .default_input_config()
            .map_err(RecordError::DefaultConfig)?;
        let negotiated =
            if default.channels() > 0 && format_priority(default.sample_format()).is_some() {
                negotiate(&default, &[])?
            } else {
                let ranges: Vec<ConfigRange> = device
                    .supported_input_configs()
                    .map_err(RecordError::SupportedConfigs)?
                    .map(|range| ConfigRange::from_cpal(&range))
                    .collect();
                negotiate(&default, &ranges)?
            };

        let channels = usize::from(negotiated.channels);
        let capacity = (negotiated.sample_rate as usize)
            .saturating_mul(RING_SECONDS)
            .max(1);
        let (producer, consumer) = RingBuffer::<f32>::new(capacity);
        let shared = Arc::new(Shared::new());
        let scratch = vec![0.0; capacity];
        let config = StreamConfig {
            channels: negotiated.channels,
            sample_rate: negotiated.sample_rate,
            buffer_size: BufferSize::Default,
        };

        let stream = match negotiated.sample_format {
            SampleFormat::F32 => {
                build_stream::<f32>(&device, config, Arc::clone(&shared), producer, channels)?
            }
            SampleFormat::I16 => {
                build_stream::<i16>(&device, config, Arc::clone(&shared), producer, channels)?
            }
            SampleFormat::I32 => {
                build_stream::<i32>(&device, config, Arc::clone(&shared), producer, channels)?
            }
            SampleFormat::U16 => {
                build_stream::<u16>(&device, config, Arc::clone(&shared), producer, channels)?
            }
            other => {
                return Err(RecordError::UnsupportedFormat {
                    sample_format: other,
                });
            }
        };

        // Publish "running" before the stream can report an error, so an error
        // callback racing with startup cannot be overwritten by a later store.
        shared.running.store(true, Ordering::Release);
        if let Err(error) = stream.play() {
            shared.running.store(false, Ordering::Release);
            return Err(RecordError::StartStream(error));
        }

        Ok(Self {
            stream,
            shared,
            consumer,
            scratch,
            device_id,
            device_name,
            sample_rate: negotiated.sample_rate,
            input_channels: negotiated.channels,
        })
    }

    /// Stable identifier of the open input device, if the backend reports one.
    pub fn device_id(&self) -> Option<&str> {
        self.device_id.as_deref()
    }

    /// Human-readable name of the input device.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Negotiated sample rate, in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Negotiated input channel count, before the downmix to mono.
    pub fn input_channels(&self) -> u16 {
        self.input_channels
    }

    /// Whether the stream is currently playing.
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// Mono frames the device delivered since construction.
    ///
    /// Includes frames that were later dropped because the lock was busy or
    /// the ring was full; those are the subset reported by
    /// [`Recorder::dropped_frames`].
    pub fn captured_frames(&self) -> u64 {
        self.shared.captured_frames.load(Ordering::Relaxed)
    }

    /// Mono frames that never reached the ring.
    ///
    /// A frame is dropped when the ring holds a full ten seconds of audio
    /// because the UI has not polled. A non-zero count is a real gap in the
    /// take, not an approximation.
    pub fn dropped_frames(&self) -> u64 {
        self.shared.dropped_frames.load(Ordering::Relaxed)
    }

    /// Send every mono frame captured since the last poll to `sink`.
    ///
    /// The samples are interleaved frames of one channel at [`sample_rate`],
    /// passed as one contiguous slice. The ring is copied into a buffer
    /// allocated once by [`Recorder::new`] before `sink` runs, so this
    /// allocates nothing per call and a slow sink never blocks the audio
    /// callback. Returns the number of frames delivered; a second immediate
    /// call returns `0` because the ring is empty.
    ///
    /// [`sample_rate`]: Recorder::sample_rate
    pub fn poll(&mut self, sink: &mut impl FnMut(&[f32])) -> usize {
        drain_consumer(&mut self.consumer, &mut self.scratch, sink)
    }

    /// Current meter values, lock-free.
    ///
    /// `peak` is the loudest absolute sample since the previous `level()` call,
    /// then resets (a peak-hold suited to a 30 fps meter); `rms` is the most
    /// recent callback block. Neither is clamped, so values above `1.0` are
    /// reported as captured. See the module docs.
    pub fn level(&self) -> Level {
        self.shared.meter.read()
    }

    /// Whether a captured block reached full scale since the last reset (Slice 8).
    ///
    /// The latch survives [`Recorder::level`] reads, so a single clipped sample
    /// between two UI frames still surfaces; only [`Recorder::reset_clip`]
    /// clears it.
    pub fn is_clipped(&self) -> bool {
        self.shared.meter.is_clipped()
    }

    /// Clear the clipping latch (Slice 8). The held peaks are untouched.
    pub fn reset_clip(&self) {
        self.shared.meter.reset_clip();
    }

    /// Stop the input stream.
    ///
    /// The running flag clears before the pause is attempted, so a failed pause
    /// still reports stopped through [`is_running`](Recorder::is_running).
    /// After this the ring keeps whatever was captured but not yet polled, so
    /// the caller can drain the tail before finishing the file. Starting again
    /// is a later slice.
    pub fn stop(&mut self) -> Result<(), RecordError> {
        self.shared.running.store(false, Ordering::Release);
        self.stream.pause().map_err(RecordError::StopStream)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Release);
        // Best effort: a device that already vanished has nothing to stop.
        let _ = self.stream.pause();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(capacity: usize) -> (Shared, Producer<f32>, Consumer<f32>) {
        let (producer, consumer) = RingBuffer::<f32>::new(capacity);
        (Shared::new(), producer, consumer)
    }

    fn drain(consumer: &mut Consumer<f32>, capacity: usize) -> Vec<f32> {
        let mut scratch = vec![0.0; capacity];
        let mut out = Vec::new();
        let delivered = drain_consumer(consumer, &mut scratch, &mut |frames| {
            out.extend_from_slice(frames);
        });
        assert_eq!(delivered, out.len(), "the count matches the sink");
        out
    }

    fn range(min_rate: u32, max_rate: u32, channels: u16, format: SampleFormat) -> ConfigRange {
        ConfigRange {
            min_rate,
            max_rate,
            channels,
            sample_format: format,
        }
    }

    #[test]
    fn mono_input_passes_through_unchanged() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(1);
        capture_block(&shared, &mut producer, &[0.5_f32, -0.25], 1, &mut pending);
        assert_eq!(drain(&mut consumer, 8), vec![0.5, -0.25]);
    }

    #[test]
    fn stereo_input_is_averaged_to_mono() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(2);
        capture_block(
            &shared,
            &mut producer,
            &[1.0_f32, 0.0, 0.5, -0.5],
            2,
            &mut pending,
        );
        assert_eq!(drain(&mut consumer, 8), vec![0.5, 0.0]);
    }

    #[test]
    fn four_channel_input_is_averaged_to_mono() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(4);
        capture_block(
            &shared,
            &mut producer,
            &[1.0_f32, 2.0, 3.0, 4.0, -1.0, -2.0, -3.0, -4.0],
            4,
            &mut pending,
        );
        assert_eq!(drain(&mut consumer, 8), vec![2.5, -2.5]);
    }

    #[test]
    fn poll_drains_everything_once_and_then_zero() {
        let (shared, mut producer, mut consumer) = channel(16);
        let mut pending = Vec::with_capacity(1);
        capture_block(
            &shared,
            &mut producer,
            &[0.1_f32, 0.2, 0.3],
            1,
            &mut pending,
        );

        assert_eq!(drain(&mut consumer, 16), vec![0.1, 0.2, 0.3]);
        let mut scratch = vec![0.0; 16];
        assert_eq!(
            drain_consumer(&mut consumer, &mut scratch, &mut |_| {}),
            0,
            "nothing new after the drain"
        );
        assert_eq!(
            shared.captured_frames.load(Ordering::Relaxed),
            3,
            "captured frames are cumulative, not drained"
        );
    }

    #[test]
    fn a_full_ring_drops_new_frames_and_counts_them() {
        let (shared, mut producer, mut consumer) = channel(2);
        let mut pending = Vec::with_capacity(1);
        capture_block(
            &shared,
            &mut producer,
            &[0.1_f32, 0.2, 0.3],
            1,
            &mut pending,
        );

        assert_eq!(
            drain(&mut consumer, 2),
            vec![0.1, 0.2],
            "the oldest audio is kept"
        );
        assert_eq!(shared.dropped_frames.load(Ordering::Relaxed), 1);
        assert_eq!(shared.captured_frames.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_frame_split_across_callbacks_is_completed() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(2);

        capture_block(
            &shared,
            &mut producer,
            &[0.0_f32, 1.0, 0.5],
            2,
            &mut pending,
        );
        assert_eq!(pending.len(), 1, "half a stereo frame waits");
        assert_eq!(shared.captured_frames.load(Ordering::Relaxed), 1);

        capture_block(&shared, &mut producer, &[0.5_f32], 2, &mut pending);
        assert!(pending.is_empty(), "the split frame was completed");
        assert_eq!(drain(&mut consumer, 8), vec![0.5, 0.5]);
        assert_eq!(shared.captured_frames.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn select_config_prefers_the_default_rate() {
        let ranges = [
            range(44_100, 44_100, 2, SampleFormat::F32),
            range(48_000, 48_000, 2, SampleFormat::I16),
        ];
        let chosen = select_config(&ranges, 48_000).expect("48 kHz is offered");
        assert_eq!(
            chosen,
            NegotiatedConfig {
                sample_rate: 48_000,
                channels: 2,
                sample_format: SampleFormat::I16,
            },
            "the default rate wins over a better format at another rate"
        );
    }

    #[test]
    fn select_config_prefers_mono_then_f32() {
        let ranges = [
            range(48_000, 48_000, 2, SampleFormat::F32),
            range(48_000, 48_000, 1, SampleFormat::I16),
            range(48_000, 48_000, 1, SampleFormat::F32),
        ];
        let chosen = select_config(&ranges, 48_000).expect("a match exists");
        assert_eq!(chosen.channels, 1, "mono avoids the downmix");
        assert_eq!(chosen.sample_format, SampleFormat::F32, "float wins");
    }

    #[test]
    fn select_config_clamps_an_unsupported_default_rate() {
        let ranges = [range(44_100, 44_100, 1, SampleFormat::F32)];
        let chosen = select_config(&ranges, 96_000).expect("a match exists");
        assert_eq!(chosen.sample_rate, 44_100, "the range's rate is used");
    }

    #[test]
    fn select_config_without_a_capturable_format_is_none() {
        let ranges = [range(48_000, 48_000, 1, SampleFormat::DsdU8)];
        assert!(select_config(&ranges, 48_000).is_none());
    }

    #[test]
    fn negotiate_keeps_the_device_default_config() {
        let default = SupportedStreamConfig::new(
            2,
            48_000,
            cpal::SupportedBufferSize::Unknown,
            SampleFormat::F32,
        );
        let chosen = negotiate(&default, &[]).expect("f32 is supported");
        assert_eq!(
            chosen,
            NegotiatedConfig {
                sample_rate: 48_000,
                channels: 2,
                sample_format: SampleFormat::F32,
            }
        );
    }

    #[test]
    fn negotiate_falls_back_when_the_default_format_is_unsupported() {
        let default = SupportedStreamConfig::new(
            2,
            48_000,
            cpal::SupportedBufferSize::Unknown,
            SampleFormat::F64,
        );
        let ranges = [range(44_100, 48_000, 1, SampleFormat::I16)];
        let chosen = negotiate(&default, &ranges).expect("i16 is supported");
        assert_eq!(
            chosen,
            NegotiatedConfig {
                sample_rate: 48_000,
                channels: 1,
                sample_format: SampleFormat::I16,
            }
        );
    }

    #[test]
    fn level_tracks_the_capture_callback() {
        let (shared, mut producer, _consumer) = channel(8);
        let mut pending = Vec::with_capacity(1);
        capture_block(&shared, &mut producer, &[0.5_f32, -0.5], 1, &mut pending);

        let level = shared.meter.read();
        assert_eq!(level.peak, 0.5, "peak is the loudest captured sample");
        assert!((level.rms - 0.5).abs() < 1e-6, "rms of 0.5 and -0.5 is 0.5");
    }

    #[test]
    fn i16_input_is_scaled_and_averaged() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(2);
        capture_block(
            &shared,
            &mut producer,
            &[i16::MAX, 0, 0, i16::MIN],
            2,
            &mut pending,
        );

        let mono = drain(&mut consumer, 8);
        assert_eq!(mono.len(), 2);
        let near_full_scale = f32::from(i16::MAX) / 32_768.0;
        assert!(
            (mono[0] - near_full_scale / 2.0).abs() < 1e-4,
            "i16 is scaled to -1.0..=1.0 then averaged: {}",
            mono[0]
        );
        assert!(
            (mono[1] + 0.5).abs() < 1e-4,
            "i16::MIN is -1.0 before averaging: {}",
            mono[1]
        );
    }

    #[test]
    fn u16_input_is_scaled_and_averaged() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(2);
        capture_block(
            &shared,
            &mut producer,
            &[u16::MAX, 32_768, 0, 32_768],
            2,
            &mut pending,
        );

        let mono = drain(&mut consumer, 8);
        assert_eq!(mono.len(), 2);
        let near_full_scale = f32::from(i16::MAX) / 32_768.0;
        assert!(
            (mono[0] - near_full_scale / 2.0).abs() < 1e-4,
            "u16::MAX is near +1.0 before averaging: {}",
            mono[0]
        );
        assert!(
            (mono[1] + 0.5).abs() < 1e-4,
            "u16 below the 32768 origin is negative: {}",
            mono[1]
        );
    }

    #[test]
    fn a_slow_sink_does_not_make_the_callback_drop() {
        let (shared, mut producer, mut consumer) = channel(8);
        let mut pending = Vec::with_capacity(1);
        capture_block(&shared, &mut producer, &[0.25_f32], 1, &mut pending);

        let mut scratch = vec![0.0; 8];
        let mut sink_pending = Vec::with_capacity(1);
        let mut seen = Vec::new();
        let delivered = drain_consumer(&mut consumer, &mut scratch, &mut |frames| {
            seen.extend_from_slice(frames);
            // Simulate the audio callback running while the sink is busy: the
            // wait-free ring accepts new frames without contention.
            capture_block(&shared, &mut producer, &[0.5_f32], 1, &mut sink_pending);
        });

        assert_eq!(delivered, 1);
        assert_eq!(seen, vec![0.25]);
        assert_eq!(
            shared.dropped_frames.load(Ordering::Relaxed),
            0,
            "a sink cannot make the wait-free callback drop"
        );
        assert_eq!(
            drain(&mut consumer, 8),
            vec![0.5],
            "the callback's frame survived"
        );
    }

    #[test]
    fn a_stopped_recorder_reports_stopped_and_polls_empty() {
        // Needs a real input device. Without one there is nothing to stop, so
        // the test is a no-op instead of a false failure; on a machine with a
        // microphone it exercises the real stream.
        let Ok(mut recorder) = Recorder::new() else {
            eprintln!("aura-record: no input device, skipping the stop test");
            return;
        };

        // Drain the tail so the ring starts empty.
        recorder.poll(&mut |_| {});
        recorder.stop().expect("the stream stops");
        assert!(!recorder.is_running(), "stop clears the running flag");

        // A callback already in flight when `pause` returned may still deliver
        // once; after draining it, a stopped stream must add nothing.
        recorder.poll(&mut |_| {});
        assert_eq!(
            recorder.poll(&mut |_| {}),
            0,
            "a stopped stream produces no new frames"
        );
    }

    #[test]
    fn sort_devices_puts_default_first_then_alphabetical() {
        let mut devices = vec![
            InputDeviceInfo {
                id: "wasapi:3".into(),
                name: "USB Mic".into(),
                default_sample_rate: Some(48_000),
                is_default: false,
            },
            InputDeviceInfo {
                id: "wasapi:1".into(),
                name: "array mic".into(),
                default_sample_rate: Some(44_100),
                is_default: false,
            },
            InputDeviceInfo {
                id: "wasapi:2".into(),
                name: "Shure MV7".into(),
                default_sample_rate: Some(48_000),
                is_default: true,
            },
        ];
        sort_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["Shure MV7", "array mic", "USB Mic"]);
    }

    #[test]
    fn opening_an_unknown_device_id_returns_device_not_found() {
        let error = match Recorder::open_device("not-a-valid-device-id") {
            Ok(_) => panic!("an invalid device id cannot open"),
            Err(error) => error,
        };
        assert!(
            matches!(error, RecordError::DeviceNotFound { ref id } if id == "not-a-valid-device-id"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn list_input_devices_reopens_the_reported_default() {
        let Ok(devices) = list_input_devices() else {
            return;
        };
        let Some(default) = devices.iter().find(|device| device.is_default) else {
            return;
        };
        let recorder = Recorder::open_device(&default.id).expect("open listed default device");
        assert_eq!(recorder.device_id(), Some(default.id.as_str()));
        assert_eq!(recorder.device_name(), default.name);
    }
}

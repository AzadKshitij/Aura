//! Aura AI: on-device model runtime.
//!
//! # Noise removal (CLN-04, D-16)
//!
//! [`denoise`] runs Xiph RNNoise's recurrent speech-denoising network through the
//! pure-Rust [`nnnoiseless`] crate. The model weights are embedded in the binary
//! (about 85 KB), so there is no install step and no network at any time.
//!
//! # Backends and the registry (D-19)
//!
//! A denoise model is any type implementing [`DenoiseBackend`]: it reports its
//! [`ModelInfo`] and processes mono audio. Models are reached through a
//! [`ModelRegistry`], which lists the available backends, names one default, and
//! exposes that default's metadata and processing. Callers (the document layer
//! and the UI) never name a backend type: they ask [`registry`] for the default
//! model. The embedded RNNoise backend, [`RnNoiseBackend`], is the only
//! implementation today and is installed by [`registry`]. A future
//! ONNX/OpenVINO DeepFilterNet-class backend is added here, as a new
//! [`DenoiseBackend`] registered in [`registry`], not in the UI (D-19, open
//! question 9). The free [`model_info`], [`is_available`] and [`denoise`]
//! functions remain thin delegates to the registry for existing callers.
//!
//! ## Amount
//!
//! The cleanup row's amount is in dB, `-6` (mild) to `-30` (strong), default
//! `-18`. It maps to a model strength by [`strength_from_db`] and is applied as
//! a wet/dry mix:
//!
//! ```text
//! out = dry + strength * (model - dry)
//! ```
//!
//! The mapping is a straight line from `0.25` at `-6 dB` to `1.0` at `-30 dB`,
//! so a larger amount always mixes in at least as much model output and is
//! never less reduction than a smaller one. A non-finite amount falls back to
//! the default `-18 dB`.
//!
//! ## Rates and length
//!
//! The model is fixed at 48 kHz mono. Downsampling to 48 kHz, and back to the
//! caller's rate when that is lower, runs through a deterministic zero-phase
//! Blackman-windowed sinc low-pass at the destination Nyquist before a
//! Catmull–Rom cubic interpolation; upsampling uses the cubic interpolator
//! alone. No extra dependency is needed. The input length is preserved exactly,
//! pure silence stays bit-exact silence, and the output is always finite.
//!
//! ## Level
//!
//! RNNoise ignores audio below a fixed silence gate, so a very quiet take would
//! pass through untouched. [`denoise`] lifts each take to the model's operating
//! level (RMS `3.0` of full scale) for the model and restores the take's own
//! level for the wet/dry mix, so the amount behaves the same at any recording
//! gain. The lift is capped so digital near-silence is not amplified without
//! bound. Input samples are clamped to `±16` for safety before that lift.
//!
//! ## Limits
//!
//! RNNoise is trained on speech. It removes steady broadband noise well while
//! keeping voiced speech intact, but musical or tonal content can be attenuated
//! when the strength is high. Its speech detector can also mistake a *pure
//! uniform white* floor for speech and preserve it; realistic room tone (pink,
//! 1/f) is removed reliably. The golden tests therefore use a pink room-tone
//! fixture for the noise-only case and measure SNR on speech-plus-noise (see the
//! test module). The model is fixed at build time and cannot be retrained per
//! take.
//!
//! ## Golden tolerances
//!
//! The integration tests pin:
//!
//! * **Noisy speech** at `-30 dB`: a speech-like harmonic stack with seeded
//!   white noise loses at least **6 dB** of the added noise in SNR for every
//!   seed, keeping a cross-correlation of at least **0.8** with the clean
//!   speech.
//! * **Room-tone-like noise** at `-30 dB`: seeded pink (1/f) noise at a quiet
//!   level drops at least **6 dB** RMS for every seed (measured mean `22.9 dB`,
//!   minimum `19.5 dB` over 8 seeds).
//! * **Clean speech** at `-18 dB` and at the strongest `-30 dB`: output RMS
//!   stays within **6 dB** of the input with a normalized cross-correlation of
//!   at least **0.8**.

#![forbid(unsafe_code)]

use std::sync::OnceLock;

use nnnoiseless::DenoiseState;

/// Default noise-removal amount, matching CLN-04 and `aura_dsp`.
pub const DEFAULT_NOISE_REDUCTION_DB: f32 = -18.0;

/// Weakest allowed amount in dB (least reduction).
const WEAKEST_DB: f32 = -6.0;
/// Strongest allowed amount in dB (most reduction).
const STRONGEST_DB: f32 = -30.0;

/// Model strength at the weakest amount.
const MIN_STRENGTH: f32 = 0.25;
/// Model strength at the strongest amount.
const MAX_STRENGTH: f32 = 1.0;

/// Sample rate the model runs at, in Hz.
const MODEL_SAMPLE_RATE: u32 = 48_000;
/// Size of the embedded weights file, in bytes.
const MODEL_SIZE_BYTES: u64 = 87_521;
/// Audio is nominally `-1..=1`; the model wants i16-range samples.
const PCM_SCALE: f32 = 32_767.0;
/// Working-sample range, matching `aura_dsp`'s sanitisation.
const SAFE_SAMPLE_LIMIT: f32 = 16.0;
/// RMS the model sees, in `-1..=1` units. RNNoise ignores audio below its
/// silence gate, which sits above full scale in this crate's scaling, so quiet
/// takes are lifted here for the model and restored afterwards.
const MODEL_TARGET_RMS: f32 = 3.0;
/// Cap on that lift, so near-digital-silence is not amplified without bound.
const MAX_MODEL_GAIN: f32 = 1_000.0;
/// Length of the anti-alias FIR. Odd so it can be symmetric.
const LOWPASS_TAPS: usize = 63;

/// Metadata for the embedded denoiser, for the UI's "On device" chip
/// (CLN-02, D-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    /// Human-readable model name.
    pub name: &'static str,
    /// Model/version whose weights are embedded.
    pub version: &'static str,
    /// Size of the embedded weights, in bytes.
    pub size_bytes: u64,
    /// Sample rate the model runs at, in Hz.
    pub sample_rate: u32,
}

/// One denoise model implementation (D-19).
///
/// The UI and the document layer reach models through the registry, never by
/// naming a backend type: [`ModelRegistry`] wraps values of this trait, so a
/// future backend slots in without touching callers.
pub trait DenoiseBackend: Send + Sync {
    /// Metadata shown in the UI's "On device" chip (CLN-02).
    fn info(&self) -> ModelInfo;
    /// Remove steady broadband noise from mono `f32` samples. The contract
    /// matches [`denoise`]: length preserved, finite, deterministic, silence
    /// stays silence, and `reduction_db` clamped to `-30..=-6`.
    fn denoise(&self, input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32>;
}

/// The embedded RNNoise backend: the only [`DenoiseBackend`] today (D-19).
///
/// It delegates to the same pipeline the free [`denoise`] function used before
/// the registry, so behaviour is unchanged.
pub struct RnNoiseBackend;

impl DenoiseBackend for RnNoiseBackend {
    fn info(&self) -> ModelInfo {
        embedded_info()
    }

    fn denoise(&self, input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
        embedded_denoise(input, sample_rate, reduction_db)
    }
}

/// The embedded backend, registered by [`registry`].
static EMBEDDED: RnNoiseBackend = RnNoiseBackend;

/// The ordered set of available denoise backends and which one is the default
/// (D-19).
///
/// The list is fixed at construction; a backend is a `&'static` value so the
/// registry can live in a [`OnceLock`] without allocation churn. The default is
/// the first backend unless [`with_default`](Self::with_default) selects another.
pub struct ModelRegistry {
    backends: Vec<&'static dyn DenoiseBackend>,
    default: usize,
}

impl ModelRegistry {
    /// Build a registry from `backends`; the first is the default.
    ///
    /// An empty registry is allowed here but [`default_model`](Self::default_model)
    /// and the delegating helpers panic on it; use [`with_default`](Self::with_default)
    /// to reject a bad index up front.
    pub fn new(backends: Vec<&'static dyn DenoiseBackend>) -> Self {
        Self {
            backends,
            default: 0,
        }
    }

    /// Build a registry whose default is `backends[index]`.
    ///
    /// Returns `None` when `index` is out of range, so a caller-supplied default
    /// never turns into a panic.
    pub fn with_default(backends: Vec<&'static dyn DenoiseBackend>, index: usize) -> Option<Self> {
        if index < backends.len() {
            Some(Self {
                backends,
                default: index,
            })
        } else {
            None
        }
    }

    /// The available backends, in registration order.
    pub fn models(&self) -> &[&'static dyn DenoiseBackend] {
        &self.backends
    }

    /// The default backend. Panics only if the registry is empty.
    pub fn default_model(&self) -> &'static dyn DenoiseBackend {
        self.backends[self.default]
    }

    /// Metadata for the default backend.
    pub fn info(&self) -> ModelInfo {
        self.default_model().info()
    }

    /// Denoise with the default backend.
    pub fn denoise(&self, input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
        self.default_model()
            .denoise(input, sample_rate, reduction_db)
    }

    /// Whether any backend is available (the registry is non-empty).
    pub fn is_available(&self) -> bool {
        !self.backends.is_empty()
    }
}

/// The process-wide registry: exactly the embedded RNNoise backend (D-19).
///
/// A future ONNX/OpenVINO DeepFilterNet-class model is added here by listing a
/// new [`DenoiseBackend`]; nothing in the UI or document layer changes.
pub fn registry() -> &'static ModelRegistry {
    static REGISTRY: OnceLock<ModelRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| ModelRegistry::new(vec![&EMBEDDED]))
}

/// Metadata for the default model, currently the embedded denoiser.
pub fn model_info() -> ModelInfo {
    registry().info()
}

/// Whether a denoiser is available. `true` while the embedded weights are
/// compiled in, which they always are.
pub fn is_available() -> bool {
    registry().is_available()
}

/// Metadata for the embedded denoiser.
fn embedded_info() -> ModelInfo {
    ModelInfo {
        name: "RNNoise",
        version: "0.5.2",
        size_bytes: MODEL_SIZE_BYTES,
        sample_rate: MODEL_SAMPLE_RATE,
    }
}

/// Map a cleanup amount in dB to a model strength in `0.25..=1.0`.
///
/// `-6 dB` maps to `0.25` and `-30 dB` to `1.0`, linearly, so the result is
/// strictly increasing as the amount gets stronger. The amount is clamped to
/// `-30..=-6`; a non-finite value uses the default `-18 dB` (CLN-04, D-16).
pub fn strength_from_db(reduction_db: f32) -> f32 {
    let db = sanitize_db(reduction_db);
    let t = (db - WEAKEST_DB) / (STRONGEST_DB - WEAKEST_DB);
    MIN_STRENGTH + t * (MAX_STRENGTH - MIN_STRENGTH)
}

/// Remove steady broadband noise from mono `f32` samples with the default model
/// from [`registry`], currently the embedded RNNoise model (CLN-04, D-16).
///
/// * `input` — mono samples, any length (empty returns empty).
/// * `sample_rate` — the caller's rate; 0 returns the input unchanged.
/// * `reduction_db` — amount clamped to `-30..=-6`; non-finite uses the default
///   `-18`. See [`strength_from_db`] for the wet/dry mapping.
///
/// Length is preserved, the output is always finite, and repeated calls on the
/// same input are bit-identical (a fresh model state each call). Pure silence
/// stays bit-exact silence.
pub fn denoise(input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
    registry().denoise(input, sample_rate, reduction_db)
}

/// The embedded RNNoise pipeline behind [`RnNoiseBackend`]. Kept private so the
/// only way to run a model is the trait object exposed by the registry.
fn embedded_denoise(input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    if sample_rate == 0 {
        return input.to_vec();
    }

    // Non-finite samples become silence; working samples sit in a safe range.
    let dry: Vec<f32> = input
        .iter()
        .map(|&sample| sanitize_sample(sample))
        .collect();

    // Pure silence stays bit-exact silence and never needs the model.
    if dry.iter().all(|&sample| sample == 0.0) {
        return vec![0.0; dry.len()];
    }

    let strength = strength_from_db(reduction_db);

    // Move to the model's rate, keeping the dry signal there for the mix.
    let dry_at_rate = if sample_rate == MODEL_SAMPLE_RATE {
        dry.clone()
    } else {
        let target = scaled_len(dry.len(), sample_rate, MODEL_SAMPLE_RATE);
        resample_to(&dry, target)
    };

    let wet = model_pass(&dry_at_rate);

    // Wet/dry mix at the model rate; strength is applied once.
    let mixed: Vec<f32> = dry_at_rate
        .iter()
        .zip(wet.iter())
        .map(|(&dry, &wet)| dry + strength * (wet - dry))
        .collect();

    // Back to the caller's rate, then pin the length and sanitise.
    let mut out = if sample_rate == MODEL_SAMPLE_RATE {
        mixed
    } else {
        resample_to(&mixed, dry.len())
    };
    out.truncate(dry.len());
    if out.len() < dry.len() {
        out.resize(dry.len(), 0.0);
    }
    for sample in &mut out {
        *sample = sanitize_sample(*sample);
    }
    out
}

/// Run the model once, at the operating level, and return it at the input level.
fn model_pass(signal: &[f32]) -> Vec<f32> {
    let gain = model_gain(signal);
    let lifted: Vec<f32> = signal.iter().map(|sample| sample * gain).collect();
    run_model(&lifted)
        .iter()
        .map(|sample| sample / gain)
        .collect()
}

/// Run the model on 48 kHz audio given in `-1..=1`, preserving input length.
///
/// The model works in 480-frame windows with a one-frame latency (output frame
/// `k` carries the processed input frame `k - 1`) and its first output frame is
/// a documented fade-in. One extra silent tail frame lets the last input frame
/// be emitted, and the fade-in frame is dropped, so the result aligns with and
/// keeps the input length.
fn run_model(input: &[f32]) -> Vec<f32> {
    let frame = DenoiseState::FRAME_SIZE;
    let frames = input.len().div_ceil(frame) + 1;
    let total = frames * frame;

    let mut in_buf = vec![0.0_f32; total];
    for (dst, &src) in in_buf.iter_mut().zip(input.iter()) {
        *dst = src * PCM_SCALE;
    }

    let mut out_buf = vec![0.0_f32; total];
    let mut state = DenoiseState::new();
    for index in 0..frames {
        let start = index * frame;
        let end = start + frame;
        state.process_frame(&mut out_buf[start..end], &in_buf[start..end]);
    }

    // Drop the fade-in frame; the model's one-frame latency is the next frame.
    out_buf[frame..frame + input.len()]
        .iter()
        .map(|&sample| sample / PCM_SCALE)
        .collect()
}

/// Gain that lifts a take's RMS to [`MODEL_TARGET_RMS`], capped at
/// [`MAX_MODEL_GAIN`].
fn model_gain(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 1.0;
    }
    let mean_square: f64 = samples
        .iter()
        .map(|&sample| f64::from(sample) * f64::from(sample))
        .sum::<f64>()
        / samples.len() as f64;
    let rms = mean_square.sqrt() as f32;
    if rms <= 0.0 {
        return 1.0;
    }
    (MODEL_TARGET_RMS / rms).clamp(0.0, MAX_MODEL_GAIN)
}

/// Output length for a rate change, rounded to the nearest sample.
fn scaled_len(len: usize, from: u32, to: u32) -> usize {
    if len == 0 {
        return 0;
    }
    let scaled = (len as u64 * to as u64 + from as u64 / 2) / from as u64;
    usize::try_from(scaled).unwrap_or(usize::MAX)
}

/// Resample to exactly `target_len` samples.
///
/// When `target_len < input.len()` the output rate is lower, so the signal is
/// first low-passed at the destination Nyquist (a zero-phase, forward-backward
/// Blackman-windowed sinc FIR) to remove content that would alias, then
/// interpolated with Catmull–Rom. Otherwise the cubic interpolator runs alone
/// (upsampling adds no new band). Both paths are deterministic and preserve the
/// requested length.
fn resample_to(input: &[f32], target_len: usize) -> Vec<f32> {
    if target_len == 0 {
        return Vec::new();
    }
    if input.is_empty() {
        return vec![0.0; target_len];
    }
    if input.len() == target_len {
        return input.to_vec();
    }

    if target_len < input.len() {
        let ratio = target_len as f32 / input.len() as f32;
        let filtered = low_pass(input, 0.5 * ratio);
        interpolate(&filtered, target_len)
    } else {
        interpolate(input, target_len)
    }
}

/// Catmull–Rom interpolation to exactly `target_len` samples.
fn interpolate(input: &[f32], target_len: usize) -> Vec<f32> {
    let last = input.len() - 1;
    let scale = input.len() as f64 / target_len as f64;
    let mut out = Vec::with_capacity(target_len);
    for index in 0..target_len {
        let pos = index as f64 * scale;
        let base = pos.floor() as usize;
        let frac = (pos - base as f64) as f32;
        let s0 = input[base.saturating_sub(1).min(last)];
        let s1 = input[base.min(last)];
        let s2 = input[(base + 1).min(last)];
        let s3 = input[(base + 2).min(last)];
        out.push(catmull_rom(s0, s1, s2, s3, frac));
    }
    out
}

/// Zero-phase low-pass with a Blackman-windowed sinc FIR at `cutoff`
/// (cycles per sample, `0 < cutoff < 0.5`).
///
/// The FIR is applied forward and then backward, which squares its magnitude
/// response and cancels its group delay, so the filtered signal stays aligned
/// with the input. Edges outside the signal are treated as zero.
fn low_pass(input: &[f32], cutoff: f32) -> Vec<f32> {
    let taps = lowpass_taps(cutoff);
    let forward = convolve(input, &taps);
    let mut backward: Vec<f32> =
        convolve(&forward.iter().rev().copied().collect::<Vec<_>>(), &taps);
    backward.reverse();
    backward
}

/// Design the symmetric FIR: sinc at `cutoff`, tapered by a Blackman window and
/// normalised to unit DC gain.
fn lowpass_taps(cutoff: f32) -> Vec<f32> {
    let half = LOWPASS_TAPS / 2;
    let mut taps = vec![0.0_f32; LOWPASS_TAPS];
    let denominator = (LOWPASS_TAPS - 1) as f32;
    let mut sum = 0.0_f32;
    for (index, tap) in taps.iter_mut().enumerate() {
        let n = index as f32 - half as f32;
        let sinc = if n == 0.0 {
            2.0 * cutoff
        } else {
            (std::f32::consts::TAU * cutoff * n).sin() / (std::f32::consts::PI * n)
        };
        let phase = std::f32::consts::TAU * index as f32 / denominator;
        let window = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
        *tap = sinc * window;
        sum += *tap;
    }
    if sum != 0.0 {
        for tap in &mut taps {
            *tap /= sum;
        }
    }
    taps
}

/// Convolve `input` with `fir`, treating out-of-range samples as zero.
fn convolve(input: &[f32], fir: &[f32]) -> Vec<f32> {
    let half = fir.len() / 2;
    let mut out = vec![0.0_f32; input.len()];
    for (index, value) in out.iter_mut().enumerate() {
        let mut acc = 0.0_f32;
        for (tap_index, &tap) in fir.iter().enumerate() {
            let source = index as isize + tap_index as isize - half as isize;
            if source >= 0 && (source as usize) < input.len() {
                acc += tap * input[source as usize];
            }
        }
        *value = acc;
    }
    out
}

/// Catmull–Rom interpolation between `s1` and `s2` at `t` in `0..=1`.
fn catmull_rom(s0: f32, s1: f32, s2: f32, s3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * s1)
        + (-s0 + s2) * t
        + (2.0 * s0 - 5.0 * s1 + 4.0 * s2 - s3) * t2
        + (-s0 + 3.0 * s1 - 3.0 * s2 + s3) * t3)
}

/// Clamp an amount to the allowed range; non-finite uses the default.
fn sanitize_db(reduction_db: f32) -> f32 {
    if reduction_db.is_finite() {
        reduction_db.clamp(STRONGEST_DB, WEAKEST_DB)
    } else {
        DEFAULT_NOISE_REDUCTION_DB
    }
}

/// Clamp a finite sample to the safe range; NaN/Inf become silence.
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-SAFE_SAMPLE_LIMIT, SAFE_SAMPLE_LIMIT)
    } else {
        0.0
    }
}

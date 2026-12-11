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
//! model. [`registry`] installs the backend [`selection`] names: the embedded
//! RNNoise backend, [`RnNoiseBackend`], by default, else an external
//! DeepFilterNet backend (EXE) when its files are present (D-20),
//! with the embedded model always the fallback. A further backend is
//! added here as a new [`DenoiseBackend`], not in the UI (D-19, open question
//! 9). The free [`model_info`], [`is_available`] and [`denoise`] functions
//! remain thin delegates to the registry for existing callers.
//!
//! ## Failure and fallback
//!
//! A backend reports failure as a [`DenoiseError`] instead of panicking or
//! returning silence. [`ModelRegistry::run`] tries the default first and then
//! the other backends in registration order, and when every one fails it returns
//! the input unchanged with `backend == "none"` and the errors listed, so a
//! broken external tool costs no take. An out-of-process model is adapted by
//! [`external::ExternalBackend`], which owns the rate conversion, the amount and
//! the length so the tool only ever sees 48 kHz mono audio. Which tool to use,
//! and where it lives, is [`config`]'s business; nothing in the UI or the
//! document layer names a backend.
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
//! caller's rate when that is lower, runs through [`aura_dsp::resample`], the
//! app's single resampler: a deterministic zero-phase Blackman-windowed sinc
//! low-pass at the destination Nyquist before a Catmull–Rom cubic
//! interpolation; upsampling uses the cubic interpolator alone. The
//! input length is preserved exactly, pure silence stays bit-exact silence, and
//! the output is always finite.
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

pub mod config;
pub mod download;
pub mod external;
pub mod external_exe;
pub mod models;

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use config::BackendSelection;
use nnnoiseless::DenoiseState;
use thiserror::Error;

pub use aura_dsp::resample::{resample_to, scaled_len};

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

/// Why a denoise backend could not produce audio.
///
/// Every backend reports failure through this type instead of panicking or
/// returning silence, so the registry can fall back to the next backend and the
/// caller can show an actionable message. The messages are written for the
/// person using the app, not for a log file.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DenoiseError {
    /// A backend, its tool or its model file is not there.
    #[error(
        "no denoise backend is available: {0}. Keep the built-in noise removal \
         selected (`AURA_DENOISE_BACKEND=embedded`), or install the external tool and \
         point the matching `AURA_DEEP_FILTER_*` variable at it."
    )]
    Unavailable(String),
    /// Talking to the tool failed (spawning it, its pipes, its files).
    #[error(
        "the denoise tool could not be started: {0}. Check that the executable path \
         is correct and that you are allowed to run it."
    )]
    Io(String),
    /// The tool ran and exited unsuccessfully.
    #[error("{}", format_process_error(*code, stderr))]
    Process {
        /// Exit code, or `None` when the process was ended by a signal.
        code: Option<i32>,
        /// What the tool wrote on standard error, possibly empty.
        stderr: String,
    },
    /// The tool did not finish in the time allowed and was stopped.
    #[error(
        "the denoise tool did not finish within {secs} s and was stopped. Try a shorter \
         take, or choose a faster backend."
    )]
    Timeout {
        /// The limit that was exceeded, in whole seconds.
        secs: u64,
    },
    /// The tool finished but its audio is unusable (wrong length, NaN, ...).
    #[error(
        "the denoise tool returned unusable audio: {0}. Check that it writes 48 kHz \
         mono `f32` samples, or switch back to the built-in noise removal."
    )]
    InvalidOutput(String),
    /// The work was abandoned before it finished.
    #[error("denoising was cancelled before it finished.")]
    Cancelled,
}

fn format_process_error(code: Option<i32>, stderr: &str) -> String {
    let status = match code {
        Some(code) => format!("exited with code {code}"),
        None => "was ended by a signal".to_string(),
    };
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!(
            "the denoise tool {status}. Its command line is likely wrong; check the \
             model file it was given."
        )
    } else {
        format!(
            "the denoise tool {status}; it reported: {stderr}. Fix the reported \
             problem or switch back to the built-in noise removal."
        )
    }
}

/// One denoise model implementation (D-19).
///
/// The UI and the document layer reach models through the registry, never by
/// naming a backend type: [`ModelRegistry`] wraps values of this trait, so a
/// future backend slots in without touching callers.
pub trait DenoiseBackend: Send + Sync {
    /// Metadata shown in the UI's "On device" chip (CLN-02).
    fn info(&self) -> ModelInfo;
    /// Whether this backend can run right now.
    ///
    /// The embedded model is always available; an external tool may not be
    /// installed. A backend that returns `false` is still tried, so it can
    /// report the specific reason through [`denoise`](Self::denoise).
    fn available(&self) -> bool {
        true
    }
    /// Remove steady broadband noise from mono `f32` samples. The contract
    /// matches [`denoise`]: length preserved, finite, deterministic, silence
    /// stays silence, and `reduction_db` clamped to `-30..=-6`. A backend that
    /// cannot run returns a [`DenoiseError`] instead of failing silently.
    fn denoise(
        &self,
        input: &[f32],
        sample_rate: u32,
        reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError>;
}

/// The embedded RNNoise backend: compiled into the binary and always available
/// (D-16, D-19). It delegates to the same pipeline the free [`denoise`] function
/// used before the registry, so behaviour is unchanged.
pub struct RnNoiseBackend;

impl DenoiseBackend for RnNoiseBackend {
    fn info(&self) -> ModelInfo {
        embedded_info()
    }

    fn denoise(
        &self,
        input: &[f32],
        sample_rate: u32,
        reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        Ok(embedded_denoise(input, sample_rate, reduction_db))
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
    /// An empty registry is allowed here, but [`default_model`](Self::default_model)
    /// and [`info`](Self::info) panic on it. The processing entry points do not:
    /// [`try_denoise`](Self::try_denoise) reports
    /// [`DenoiseError::Unavailable`], while [`run`](Self::run) and
    /// [`denoise`](Self::denoise) return the input unchanged. Use
    /// [`with_default`](Self::with_default) to reject a bad index up front.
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

    /// The backends in the order [`try_denoise`](Self::try_denoise) and
    /// [`run`](Self::run) try them: the default first, then the rest in
    /// registration order.
    fn attempt_order(&self) -> impl Iterator<Item = &'static dyn DenoiseBackend> + '_ {
        let default = self.backends.iter().skip(self.default).take(1).copied();
        let rest = self
            .backends
            .iter()
            .enumerate()
            .filter(move |(index, _)| *index != self.default)
            .map(|(_, backend)| *backend);
        default.chain(rest)
    }

    /// Denoise, trying the default backend first and then the others in
    /// registration order.
    ///
    /// Returns the first success. When every backend fails, returns the last
    /// error; an empty registry returns
    /// [`DenoiseError::Unavailable`](DenoiseError::Unavailable). Unlike
    /// [`run`](Self::run) this loses the other errors, so use [`run`](Self::run)
    /// when the caller wants to report which backends were tried.
    pub fn try_denoise(
        &self,
        input: &[f32],
        sample_rate: u32,
        reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        let mut last_error = DenoiseError::Unavailable("no denoise backend is registered".into());
        for backend in self.attempt_order() {
            match backend.denoise(input, sample_rate, reduction_db) {
                Ok(samples) => return Ok(samples),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    /// Denoise with fallback, reporting which backend ran and what failed.
    ///
    /// The default backend is tried first, then the others in registration
    /// order, and the first success wins. **When every backend fails this does
    /// not raise: the samples are returned unchanged** (`input.to_vec()`),
    /// `backend` is `"none"`, and `failures` lists every backend with its
    /// error. That explicit fallback keeps a broken external tool from losing a
    /// take, and makes the degradation visible to the caller instead of silent.
    pub fn run(&self, input: &[f32], sample_rate: u32, reduction_db: f32) -> DenoiseRun {
        let mut failures = Vec::new();
        for backend in self.attempt_order() {
            match backend.denoise(input, sample_rate, reduction_db) {
                Ok(samples) => {
                    return DenoiseRun {
                        samples,
                        backend: backend.info().name,
                        failures,
                    };
                }
                Err(error) => failures.push((backend.info().name, error)),
            }
        }
        DenoiseRun {
            samples: input.to_vec(),
            backend: "none",
            failures,
        }
    }

    /// Denoise with the default backend, falling back as [`run`](Self::run)
    /// describes.
    ///
    /// This is the pre-seam signature kept for the document layer: it always
    /// returns audio of the input length. Callers that need to know whether a
    /// model actually ran use [`run`](Self::run) or
    /// [`try_denoise`](Self::try_denoise).
    pub fn denoise(&self, input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
        self.run(input, sample_rate, reduction_db).samples
    }

    /// Whether any backend is available (the registry is non-empty).
    pub fn is_available(&self) -> bool {
        !self.backends.is_empty()
    }
}

/// The result of one [`ModelRegistry::run`], including the fallback.
///
/// See [`ModelRegistry::run`] for the order backends are tried in and for the
/// explicit "return the input unchanged" fallback when every backend fails.
#[derive(Debug, Clone, PartialEq)]
pub struct DenoiseRun {
    /// The processed audio, or the input unchanged when nothing succeeded.
    pub samples: Vec<f32>,
    /// Name of the backend that produced [`samples`](Self::samples), or
    /// `"none"` when every backend failed.
    pub backend: &'static str,
    /// Every backend that failed, in the order tried, with its error.
    pub failures: Vec<(&'static str, DenoiseError)>,
}

/// Sentinel meaning "the runtime selection has not been read yet".
const SELECTION_UNREAD: u8 = u8::MAX;

/// The backend the app is using right now (D-19, D-20).
///
/// The value starts unread; the first [`selection`] call fills it from
/// [`config::selected_backend`], which is the environment override. The app then
/// replaces it with the saved choice through [`select_for_session`] or
/// [`select`], so a UI selection takes effect without a restart while tests that
/// never touch it keep the embedded model.
static SELECTED: AtomicU8 = AtomicU8::new(SELECTION_UNREAD);

/// The `deep-filter.exe` adapter, built once so [`registry_from`] can borrow it.
static EXE_BACKEND: OnceLock<external::ExternalBackend<external_exe::DeepFilterExeTool>> =
    OnceLock::new();

/// The registries built so far, one slot per [`BackendSelection`] byte, so a
/// switch back to an earlier choice reuses the same `&'static` registry instead
/// of leaking a new one. A slot is cleared when its selection is picked again,
/// which re-checks whether the external tool is now installed.
static REGISTRIES: Mutex<[Option<&'static ModelRegistry>; 2]> = Mutex::new([None; 2]);

/// One byte per [`BackendSelection`], for [`SELECTED`].
fn encode_selection(selection: BackendSelection) -> u8 {
    match selection {
        BackendSelection::Embedded => 0,
        BackendSelection::DeepFilterExe => 1,
    }
}

/// The inverse of [`encode_selection`]; an unknown byte means the embedded model.
fn decode_selection(value: u8) -> BackendSelection {
    match value {
        1 => BackendSelection::DeepFilterExe,
        _ => BackendSelection::Embedded,
    }
}

/// The backend the app currently uses (D-19, D-20).
///
/// The first call reads [`config::selected_backend`], so an environment override
/// set before startup wins. The app restores the choice saved by an earlier run
/// with [`select_for_session`] at startup, and every later call returns the value
/// set by [`select_for_session`] or [`select`]. A test that never touches either
/// keeps the embedded model.
pub fn selection() -> BackendSelection {
    let raw = SELECTED.load(Ordering::Acquire);
    if raw != SELECTION_UNREAD {
        return decode_selection(raw);
    }
    let initial = config::selected_backend();
    // A race is harmless: both callers read the same environment.
    let _ = SELECTED.compare_exchange(
        SELECTION_UNREAD,
        encode_selection(initial),
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    decode_selection(SELECTED.load(Ordering::Acquire))
}

/// Switch the backend for this run only, without touching the saved choice.
///
/// The next [`registry`] call builds from the new selection. This is what tests
/// and a one-off override use; the UI calls [`select`] so the choice survives a
/// restart.
pub fn select_for_session(selection: BackendSelection) {
    // Re-check the tool's availability: the person may have just installed it.
    forget_registry(selection);
    SELECTED.store(encode_selection(selection), Ordering::Release);
}

/// Drop the cached registry for `selection` so the next [`registry`] rebuilds it,
/// re-checking whether the external tool is installed.
fn forget_registry(selection: BackendSelection) {
    let slot = usize::from(encode_selection(selection));
    if let Ok(mut registries) = REGISTRIES.lock() {
        registries[slot] = None;
    }
}

/// Switch the backend and remember it for the next launch (D-19, D-20).
///
/// The in-memory switch happens even when the file write fails, so the person
/// using the app sees the backend they picked; the error is returned so the UI
/// can say the choice will not survive a restart.
pub fn select(selection: BackendSelection) -> std::io::Result<()> {
    select_for_session(selection);
    config::save_selection(selection)
}

/// The registry [`registry`] installs for a chosen backend (D-19, D-20).
///
/// [`BackendSelection::Embedded`] is the embedded model alone.
/// [`BackendSelection::DeepFilterExe`] adds the `deep-filter.exe` backend as the
/// default, with the embedded model kept as the fallback. When the external
/// tool's files are missing, the registry is embedded-only, so the "On device"
/// chip stays honest and a take always runs.
pub fn registry_from(selection: BackendSelection) -> ModelRegistry {
    match selection {
        BackendSelection::Embedded => ModelRegistry::new(vec![&EMBEDDED]),
        BackendSelection::DeepFilterExe => registry_with(exe_backend()),
    }
}

/// A registry whose default is the borrowed external backend and whose fallback
/// is the embedded model; embedded-only when the tool is not installed.
fn registry_with(backend: &'static dyn DenoiseBackend) -> ModelRegistry {
    if !backend.available() {
        return ModelRegistry::new(vec![&EMBEDDED]);
    }
    ModelRegistry::with_default(vec![backend, &EMBEDDED], 0).expect("two backends")
}

/// The shared `deep-filter.exe` adapter, built on first use.
fn exe_backend() -> &'static external::ExternalBackend<external_exe::DeepFilterExeTool> {
    EXE_BACKEND.get_or_init(external_exe::backend)
}

/// A registry whose default is `backend` and whose fallback is the embedded
/// model.
///
/// When `backend` is not [`available`](DenoiseBackend::available) it is left
/// out entirely and the registry is the embedded model alone: a missing
/// external tool costs no take and no error at startup. Otherwise `backend`
/// becomes the default and the embedded model is registered behind it, so a
/// failure falls back as [`ModelRegistry::run`] describes.
///
/// The value is leaked once (`Box::leak`) to obtain the `&'static` the registry
/// stores, so this is meant for the process-wide [`registry`] and for tests,
/// not for a hot path or repeated calls.
pub fn registry_with_backend<B: DenoiseBackend + 'static>(backend: B) -> ModelRegistry {
    if !backend.available() {
        return ModelRegistry::new(vec![&EMBEDDED]);
    }
    let external: &'static dyn DenoiseBackend = Box::leak(Box::new(backend));
    ModelRegistry::with_default(vec![external, &EMBEDDED], 0).expect("two backends")
}

/// The process-wide registry for the backend [`selection`] names, else the
/// embedded RNNoise model (D-19, D-20).
///
/// With no configuration this is exactly the embedded backend, which is what
/// the document layer and the UI get. `AURA_DENOISE_BACKEND=deepfilter-exe`, or
/// a choice saved by [`select`], makes the external tool the default when its
/// files are present; the embedded model stays registered as the fallback. The
/// registry is built once per selection and reused; [`select_for_session`] and
/// [`select`] clear the slot so a just-installed tool is picked up without a
/// restart.
pub fn registry() -> &'static ModelRegistry {
    let selection = selection();
    let slot = usize::from(encode_selection(selection));
    let mut registries = REGISTRIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(registry) = registries[slot] {
        return registry;
    }
    let registry: &'static ModelRegistry = Box::leak(Box::new(registry_from(selection)));
    registries[slot] = Some(registry);
    registry
}

/// Metadata for the default model installed by [`registry`].
pub fn model_info() -> ModelInfo {
    registry().info()
}

/// Whether a denoiser is available. `true` while the embedded weights are
/// compiled in, which they always are.
pub fn is_available() -> bool {
    registry().is_available()
}

/// Whether `selection` can run right now (D-20).
///
/// The embedded model always can. An external backend can when its files are
/// present at their configured paths, which is the same test
/// [`registry_from`] applies before it makes the tool the default. The Cleanup
/// sheet uses this to tell an installed model from one that still needs a
/// download, without building a registry on every paint.
pub fn backend_ready(selection: BackendSelection) -> bool {
    match selection {
        BackendSelection::Embedded => true,
        BackendSelection::DeepFilterExe => config::deep_filter_exe_path().is_file(),
    }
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
/// from [`registry`] (CLN-04, D-16).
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
    let len = dry.len();

    // Pure silence stays bit-exact silence and never needs the model.
    if dry.iter().all(|&sample| sample == 0.0) {
        return vec![0.0; len];
    }

    let strength = strength_from_db(reduction_db);

    // Move to the model's rate, keeping the dry signal there for the mix. At the
    // model's own rate the sanitised buffer is that signal, so it is moved, and at
    // any other rate it is released as soon as the resample exists. At most two
    // whole-take buffers are live from here on (D-37, slice 17B).
    let mut dry_at_rate = if sample_rate == MODEL_SAMPLE_RATE {
        dry
    } else {
        let target = scaled_len(len, sample_rate, MODEL_SAMPLE_RATE);
        let resampled = resample_to(&dry, target);
        drop(dry);
        resampled
    };

    let wet = model_pass(&dry_at_rate);

    // Wet/dry mix at the model rate, written into the dry buffer; strength is
    // applied once.
    for (dry, &wet) in dry_at_rate.iter_mut().zip(wet.iter()) {
        *dry += strength * (wet - *dry);
    }
    drop(wet);

    // Back to the caller's rate, then pin the length and sanitise.
    let mut out = if sample_rate == MODEL_SAMPLE_RATE {
        dry_at_rate
    } else {
        resample_to(&dry_at_rate, len)
    };
    out.truncate(len);
    if out.len() < len {
        out.resize(len, 0.0);
    }
    for sample in &mut out {
        *sample = sanitize_sample(*sample);
    }
    out
}

/// Run the model once, at the operating level, and return it at the input level.
fn model_pass(signal: &[f32]) -> Vec<f32> {
    let gain = model_gain(signal);
    let wet = run_model(signal, gain);
    debug_assert_eq!(wet.len(), signal.len());
    wet
}

/// Run the model on 48 kHz audio given in `-1..=1` after lifting it by `gain`,
/// returning it at the input level and preserving input length.
///
/// The model works in 480-frame windows with a one-frame latency (output frame
/// `k` carries the processed input frame `k - 1`) and its first output frame is
/// a documented fade-in. One extra silent tail frame lets the last input frame
/// be emitted, and the fade-in frame is dropped, so the result aligns with and
/// keeps the input length.
///
/// The input is lifted and scaled one window at a time into a small buffer, and
/// the output is turned back into the input level in place, so the only whole-take
/// allocation is the output itself. The arithmetic is unchanged, sample for sample
/// (D-37, slice 17B).
fn run_model(input: &[f32], gain: f32) -> Vec<f32> {
    let frame = DenoiseState::FRAME_SIZE;
    let frames = input.len().div_ceil(frame) + 1;

    let mut out_buf = vec![0.0_f32; frames * frame];
    let mut in_frame = vec![0.0_f32; frame];
    let mut state = DenoiseState::new();
    for index in 0..frames {
        let start = index * frame;
        in_frame.fill(0.0);
        let window = input.get(start..).unwrap_or(&[]);
        for (dst, &src) in in_frame.iter_mut().zip(window) {
            *dst = (src * gain) * PCM_SCALE;
        }
        state.process_frame(&mut out_buf[start..start + frame], &in_frame);
    }

    // Drop the fade-in frame; the model's one-frame latency is the next frame.
    out_buf.drain(..frame);
    out_buf.truncate(input.len());
    for sample in &mut out_buf {
        *sample = (*sample / PCM_SCALE) / gain;
    }
    out_buf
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded pipeline as it was before slice 17B, which kept every stage in
    /// its own whole-take buffer. Kept only so the lean version can be held to
    /// the same output, bit for bit.
    fn reference_denoise(input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
        let dry: Vec<f32> = input
            .iter()
            .map(|&sample| sanitize_sample(sample))
            .collect();
        if dry.iter().all(|&sample| sample == 0.0) {
            return vec![0.0; dry.len()];
        }
        let strength = strength_from_db(reduction_db);
        let dry_at_rate = if sample_rate == MODEL_SAMPLE_RATE {
            dry.clone()
        } else {
            let target = scaled_len(dry.len(), sample_rate, MODEL_SAMPLE_RATE);
            resample_to(&dry, target)
        };

        let gain = model_gain(&dry_at_rate);
        let lifted: Vec<f32> = dry_at_rate.iter().map(|sample| sample * gain).collect();
        let frame = DenoiseState::FRAME_SIZE;
        let frames = lifted.len().div_ceil(frame) + 1;
        let total = frames * frame;
        let mut in_buf = vec![0.0_f32; total];
        for (dst, &src) in in_buf.iter_mut().zip(lifted.iter()) {
            *dst = src * PCM_SCALE;
        }
        let mut out_buf = vec![0.0_f32; total];
        let mut state = DenoiseState::new();
        for index in 0..frames {
            let start = index * frame;
            let end = start + frame;
            state.process_frame(&mut out_buf[start..end], &in_buf[start..end]);
        }
        let model: Vec<f32> = out_buf[frame..frame + lifted.len()]
            .iter()
            .map(|&sample| sample / PCM_SCALE)
            .collect();
        let wet: Vec<f32> = model.iter().map(|sample| sample / gain).collect();

        let mixed: Vec<f32> = dry_at_rate
            .iter()
            .zip(wet.iter())
            .map(|(&dry, &wet)| dry + strength * (wet - dry))
            .collect();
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

    /// Deterministic noise under a slow tone, in `-1..=1`.
    fn take(len: usize, seed: u32) -> Vec<f32> {
        let mut state = seed | 1;
        (0..len)
            .map(|index| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = (state as f32 / u32::MAX as f32) * 2.0 - 1.0;
                0.3 * (index as f32 * 0.05).sin() + 0.05 * noise
            })
            .collect()
    }

    #[test]
    fn the_lean_denoiser_matches_the_buffer_per_stage_one_bit_for_bit() {
        // A whole number of model windows, a ragged tail, shorter than one window,
        // one sample, and a rate that needs resampling both ways.
        for (len, rate) in [
            (48_000, 48_000),
            (48_000 + 137, 48_000),
            (300, 48_000),
            (1, 48_000),
            (44_100 + 11, 44_100),
            (16_000, 16_000),
        ] {
            let input = take(len, 7 + len as u32);
            for db in [-6.0, -18.0, -30.0] {
                let lean = embedded_denoise(&input, rate, db);
                let old = reference_denoise(&input, rate, db);
                assert_eq!(lean.len(), old.len(), "length at {len} frames, {rate} Hz");
                let same = lean
                    .iter()
                    .zip(old.iter())
                    .all(|(a, b)| a.to_bits() == b.to_bits());
                assert!(same, "output differs at {len} frames, {rate} Hz, {db} dB");
            }
        }
    }
}

//! Aura DSP: offline cleanup processors for mono `f32` samples at a sample rate.
//!
//! The crate is pure DSP: no files, no UI, no threads, no allocation inside the
//! per-sample loops. Cleanup is one re-editable operation (D-05), applied to a
//! mono buffer (D-10), and a pass that is off is not run at all.
//!
//! # Public API
//!
//! * [`noise_removal`] — CLN-04/CLN-05 broadband reduction (`-6..=-30 dB`).
//! * [`de_hum`] — CLN-05 mains hum and harmonics, 50/60 Hz or auto.
//! * [`de_ess`] — CLN-06 sibilance reduction, 4–9 kHz split.
//! * [`high_pass`] — Pro rumble filter at `60 / 80 / 100 Hz` ([`HIGH_PASS_CHOICES_HZ`]).
//! * [`voice_tone`] — 3-band Warmth / Presence / Air shaping ([`ToneSettings`]).
//! * [`voice_leveler`] — gentle RMS leveler that evens out quiet and loud phrases.
//! * [`normalize_loudness`] / [`measure_loudness`] — CLN-07 integrated loudness
//!   (`-14 / -16 / -23 LUFS`) with a `-1.0 dBTP` true-peak lookahead limiter.
//! * [`apply_cleanup`] with [`CleanupSettings`] — run the enabled passes in the
//!   order the sheet lists them.
//! * [`analyze`] / [`suggest`] — CLN-17 bounded scan of a take and the settings it proposes.
//! * [`resample`] — the app's single resampler: [`resample::resample_to`] and
//!   [`resample::scaled_len`], deterministic and exact-length.
//! * [`time_scale_speech`] — natural-pitch playback speed ([`PLAYBACK_RATES`]).
//!
//! Every processor preserves length, is deterministic, keeps pure silence at
//! pure silence, and produces finite output for any input. Parameters are
//! sanitised once at entry: non-finite values fall back to the documented
//! default and ranges are clamped. Working samples are clamped to `±16` and
//! non-finite samples are treated as silence, so `f32::MAX` or NaN can neither
//! overflow the maths nor poison the output.
//!
//! # Example
//!
//! ```
//! use aura_dsp::{CleanupSettings, DeEssSettings, apply_cleanup};
//!
//! let input = vec![0.0f32; 1000];
//! let settings = CleanupSettings {
//!     noise_removal: Some(-18.0),
//!     de_ess: Some(DeEssSettings::default()),
//!     ..CleanupSettings::default()
//! };
//! let cleaned = apply_cleanup(&input, 48_000, &settings);
//! assert_eq!(cleaned.len(), input.len());
//! ```

#![forbid(unsafe_code)]

mod analyze;
mod biquad;
mod deess;
mod dehum;
mod leveler;
mod loudness;
mod noise;
pub mod resample;
mod silence;
mod timescale;
mod tone;
mod util;

pub use analyze::{Cell, FindingKind, Findings, HumFinding, Severity, Spot, analyze, suggest};
pub use deess::{DeEssSettings, de_ess};
pub use dehum::{DeHumSettings, HumTarget, de_hum, resolve_hum_target};
pub use leveler::{DEFAULT_LEVELER_AMOUNT, LevelerSettings, voice_leveler};
pub use loudness::{
    LoudnessMeasurement, LoudnessTarget, TRUE_PEAK_CEILING_DBTP, measure_loudness,
    normalize_loudness,
};
pub use noise::noise_removal;
pub use silence::{
    DEFAULT_KEEP_SILENCE_SECS, DEFAULT_MIN_SILENCE_SECS, DEFAULT_SILENCE_THRESHOLD_DB,
    KEEP_SILENCE_MAX_SECS, KEEP_SILENCE_MIN_SECS, MIN_SILENCE_MAX_SECS, MIN_SILENCE_MIN_SECS,
    SILENCE_THRESHOLD_MAX_DB, SILENCE_THRESHOLD_MIN_DB, SilenceSettings, find_removable_silences,
};
pub use timescale::{PLAYBACK_RATES, time_scale_speech};
pub use tone::{
    DEFAULT_HIGH_PASS_HZ, HIGH_PASS_CHOICES_HZ, TONE_MAX_DB, TONE_MIN_DB, ToneSettings, high_pass,
    voice_tone,
};

/// Default noise-removal amount from CLN-04.
pub const DEFAULT_NOISE_REDUCTION_DB: f32 = -18.0;

/// Settings for one cleanup operation (CLN-03..CLN-07).
///
/// `None` means the row is off. `Some` carries the row's parameters; they are
/// clamped when the pass runs.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CleanupSettings {
    /// Noise removal amount in dB, CLN-04 range `-30..=-6`, default `-18`.
    pub noise_removal: Option<f32>,
    /// De-hum settings, CLN-05.
    pub de_hum: Option<DeHumSettings>,
    /// De-ess settings, CLN-06.
    pub de_ess: Option<DeEssSettings>,
    /// High-Pass cutoff in Hz, clamped to `20..=300` when it runs (offered as 60/80/100).
    pub high_pass_hz: Option<f32>,
    /// Voice Tone band gains (Warmth / Presence / Air).
    pub tone: Option<ToneSettings>,
    /// Voice leveler settings (gentle RMS phrase leveling).
    pub leveler: Option<LevelerSettings>,
    /// Integrated loudness normalization target, CLN-07 (`-14 / -16 / -23 LUFS`, `-1.0 dBTP`).
    pub loudness: Option<LoudnessTarget>,
}

impl CleanupSettings {
    /// True when no pass is enabled.
    pub fn is_empty(&self) -> bool {
        self.noise_removal.is_none()
            && self.de_hum.is_none()
            && self.de_ess.is_none()
            && self.high_pass_hz.is_none()
            && self.tone.is_none()
            && self.leveler.is_none()
            && self.loudness.is_none()
    }
}

/// Run the enabled cleanup passes in sheet order: high-pass, noise removal,
/// de-hum, de-ess, voice tone, voice leveler, loudness.
///
/// The High-Pass runs first so rumble never confuses the denoiser or the
/// leveler, and the Voice Tone runs after de-ess so it does not re-brighten the
/// sibilance that pass just removed (Slice 9).
///
/// The input is never mutated. An empty buffer returns an empty buffer.
pub fn apply_cleanup(input: &[f32], sample_rate: u32, settings: &CleanupSettings) -> Vec<f32> {
    apply_cleanup_owned(input.to_vec(), sample_rate, settings)
}

/// [`apply_cleanup`] over a buffer the caller no longer needs.
///
/// Same passes, same order, same output, but the input is moved in, so a take
/// costs one buffer plus the pass in flight instead of a copy of itself first
/// (D-37, slice 17B). Each pass's input is dropped when the next one exists.
pub fn apply_cleanup_owned(
    input: Vec<f32>,
    sample_rate: u32,
    settings: &CleanupSettings,
) -> Vec<f32> {
    let mut current = input;

    if let Some(cutoff_hz) = settings.high_pass_hz {
        current = high_pass(&current, sample_rate, cutoff_hz);
    }
    if let Some(reduction_db) = settings.noise_removal {
        current = noise_removal(&current, sample_rate, reduction_db);
    }
    if let Some(hum) = settings.de_hum {
        current = de_hum(&current, sample_rate, hum);
    }
    if let Some(ess) = settings.de_ess {
        current = de_ess(&current, sample_rate, ess);
    }
    if let Some(tone) = settings.tone {
        current = voice_tone(&current, sample_rate, tone);
    }
    if let Some(leveler) = settings.leveler {
        current = voice_leveler(&current, sample_rate, leveler);
    }
    if let Some(target) = settings.loudness {
        current = normalize_loudness(&current, sample_rate, target);
    }

    current
}

#[cfg(test)]
mod tests {
    use super::{CleanupSettings, DEFAULT_NOISE_REDUCTION_DB, apply_cleanup};

    #[test]
    fn empty_settings_are_a_copy() {
        let input: Vec<f32> = (0..64).map(|i| i as f32 / 64.0).collect();
        let out = apply_cleanup(&input, 48_000, &CleanupSettings::default());
        assert_eq!(out, input);
        assert!(CleanupSettings::default().is_empty());
    }

    #[test]
    fn the_owned_entry_point_gives_the_same_samples() {
        let input: Vec<f32> = (0..9_600)
            .map(|i| 0.4 * (i as f32 * 0.03).sin() + 0.02 * (i as f32 * 1.7).cos())
            .collect();
        let settings = CleanupSettings {
            high_pass_hz: Some(80.0),
            ..CleanupSettings::default()
        };
        let borrowed = apply_cleanup(&input, 48_000, &settings);
        let owned = super::apply_cleanup_owned(input.clone(), 48_000, &settings);
        assert_eq!(borrowed.len(), owned.len());
        assert!(
            borrowed
                .iter()
                .zip(&owned)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        assert_ne!(owned, input, "the high-pass changed something");
    }

    #[test]
    fn default_noise_reduction_matches_cln_04() {
        assert_eq!(DEFAULT_NOISE_REDUCTION_DB, -18.0);
    }

    #[test]
    fn empty_input_stays_empty() {
        let settings = CleanupSettings {
            noise_removal: Some(-18.0),
            ..CleanupSettings::default()
        };
        assert!(apply_cleanup(&[], 48_000, &settings).is_empty());
    }
}

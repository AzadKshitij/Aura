//! CLN-05: mains hum removal with cascaded notch biquads.
//!
//! # Algorithm
//!
//! The fundamental is either fixed at 50/60 Hz or detected from the first two
//! seconds with a Goertzel probe (the sheet's `Auto`). A cascade of RBJ notch
//! biquads is placed at the fundamental and at each harmonic up to the selected
//! count (2/3/4, default 3). `Q = 30` keeps each notch narrow: about 1.7 Hz wide
//! at 50 Hz, so speech a few Hz away is untouched. The output is a dry/wet mix
//! controlled by `amount`, so `0` is an exact copy and `100` is the full notch.
//!
//! # Limits
//!
//! Notches only cancel steady tones at the derived frequencies. Hum that drifts
//! more than a hertz, or is not a clean harmonic series, is only partly
//! removed. Filters start at rest, so a silent buffer stays exact silence.
//! Non-finite `amount` falls back to the default; samples are clamped to `±16`
//! and non-finite samples become silence, so the output is always finite.

use crate::biquad::Biquad;
use crate::util::{sanitize_amount, sanitize_sample};

/// Which mains fundamental to notch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HumTarget {
    /// Probe the first two seconds and pick 50 or 60 Hz.
    #[default]
    Auto,
    /// 50 Hz mains.
    Hz50,
    /// 60 Hz mains.
    Hz60,
}

/// Settings for one de-hum pass (CLN-05).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeHumSettings {
    /// Fundamental selection. CLN-05 default is `Auto`.
    pub target: HumTarget,
    /// Highest harmonic to notch, `1..=4` (the sheet offers 2/3/4). Default 3.
    pub harmonics: u8,
    /// Removal strength `0..=100`; `0` is an exact no-op. Default 100.
    pub amount: f32,
}

impl Default for DeHumSettings {
    fn default() -> Self {
        Self {
            target: HumTarget::Auto,
            harmonics: 3,
            amount: 100.0,
        }
    }
}

/// Notch mains hum from mono `f32` samples.
///
/// Length is preserved; empty input returns empty; the output is always finite
/// and non-finite samples are treated as silence.
pub fn de_hum(input: &[f32], sample_rate: u32, settings: DeHumSettings) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    let amount = sanitize_amount(settings.amount, DeHumSettings::default().amount);
    if amount <= 0.0 || sample_rate == 0 {
        return input.to_vec();
    }

    let fundamental = match settings.target {
        HumTarget::Hz50 => 50.0,
        HumTarget::Hz60 => 60.0,
        HumTarget::Auto => detect_fundamental(input, sample_rate),
    };
    let harmonics = settings.harmonics.clamp(1, 4);
    let sample_rate_f = sample_rate as f32;

    let mut filters: Vec<Biquad> = Vec::with_capacity(harmonics as usize);
    for harmonic in 1..=harmonics {
        let freq = fundamental * harmonic as f32;
        if freq < 0.45 * sample_rate_f {
            filters.push(Biquad::notch(sample_rate_f, freq, 30.0));
        }
    }
    if filters.is_empty() {
        return input.to_vec();
    }

    let wet = amount / 100.0;

    // Warm the notch states on the start of the buffer so the first hum cycle
    // does not ring through the filter's zero-state transient. One second of
    // pre-roll (never more than half the buffer) settles a Q=30 notch at 50 Hz.
    let warmup = ((sample_rate_f * 1.0) as usize).min(input.len() / 2);
    for &sample in &input[..warmup] {
        let mut notched = sanitize_sample(sample);
        for filter in filters.iter_mut() {
            notched = filter.process(notched);
        }
    }

    let mut out = Vec::with_capacity(input.len());
    for &sample in input {
        let sample = sanitize_sample(sample);
        let mut notched = sample;
        for filter in filters.iter_mut() {
            notched = filter.process(notched);
        }
        out.push(sample + wet * (notched - sample));
    }
    out
}

fn detect_fundamental(input: &[f32], sample_rate: u32) -> f32 {
    let sample_rate_f = sample_rate as f32;
    let probe_len = ((sample_rate_f * 2.0) as usize).min(input.len());
    let probe = &input[..probe_len];
    let power_50 = goertzel_power(probe, sample_rate_f, 50.0);
    let power_60 = goertzel_power(probe, sample_rate_f, 60.0);
    if power_60 > power_50 { 60.0 } else { 50.0 }
}

/// Resolve a [`HumTarget`] against a take's first 2 s, so a sampled preview uses the
/// same mains frequency as the whole-take Apply. `Auto` probes `input` (the take's
/// first channel); fixed targets pass through.
pub fn resolve_hum_target(input: &[f32], sample_rate: u32, target: HumTarget) -> HumTarget {
    match target {
        HumTarget::Auto => {
            if detect_fundamental(input, sample_rate) > 55.0 {
                HumTarget::Hz60
            } else {
                HumTarget::Hz50
            }
        }
        fixed => fixed,
    }
}

fn goertzel_power(samples: &[f32], sample_rate: f32, freq: f32) -> f64 {
    if samples.is_empty() || sample_rate <= 0.0 {
        return 0.0;
    }
    let omega = 2.0 * std::f64::consts::PI * freq as f64 / sample_rate as f64;
    let coeff = 2.0 * omega.cos();
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    for &sample in samples {
        let s0 = sample as f64 + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::{DeHumSettings, HumTarget, de_hum, goertzel_power, resolve_hum_target};

    #[test]
    fn resolve_auto_picks_the_probed_mains_frequency() {
        let sr = 48_000;
        let hum60: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 60.0 * i as f32 / sr as f32).sin())
            .collect();
        let hum50: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 50.0 * i as f32 / sr as f32).sin())
            .collect();

        assert_eq!(
            resolve_hum_target(&hum60, sr, HumTarget::Auto),
            HumTarget::Hz60
        );
        assert_eq!(
            resolve_hum_target(&hum50, sr, HumTarget::Auto),
            HumTarget::Hz50
        );
        assert_eq!(
            resolve_hum_target(&hum60, sr, HumTarget::Hz50),
            HumTarget::Hz50,
            "a fixed target passes through"
        );
    }

    #[test]
    fn goertzel_finds_a_tone() {
        let sr = 48_000.0;
        let samples: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 50.0 * i as f32 / sr).sin())
            .collect();
        let p50 = goertzel_power(&samples, sr, 50.0);
        let p60 = goertzel_power(&samples, sr, 60.0);
        assert!(p50 > p60 * 100.0);
    }

    #[test]
    fn amount_zero_is_byte_for_byte_identity() {
        let input: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.01).sin()).collect();
        let settings = DeHumSettings {
            amount: 0.0,
            ..DeHumSettings::default()
        };
        let out = de_hum(&input, 48_000, settings);
        assert_eq!(input, out);
        assert_eq!(settings.target, HumTarget::Auto);
    }
}

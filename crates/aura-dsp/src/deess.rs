//! CLN-06: de-essing with a band split and a compressor on the sibilance band.
//!
//! # Algorithm
//!
//! The signal is split with a band built from a second-order (12 dB/oct)
//! high-pass at `center_hz` and a second-order low-pass at `2 * center_hz`; the
//! default 4.5 kHz centre yields the 4.5–9 kHz sibilance band. A one-pole peak
//! follower (`1 ms` attack, `50 ms` release) drives a downward compressor on
//! that band:
//!
//! ```text
//! over_db = 20 log10(env / threshold)
//! gain_db = -over_db * (1 - 1 / ratio)
//! output  = input - amount * (1 - gain) * band
//! ```
//!
//! Threshold is relative to the buffer peak (`15 %`, clamped to a sane range)
//! so quiet and loud takes behave alike. `ratio` rises from 2 to 20 with
//! `amount`, and `amount` also scales how much of the compressed band is
//! subtracted, so `0` is a byte-exact no-op and `100` is the strongest.
//!
//! # Limits
//!
//! The split and the subtraction are minimum-phase, so the band is not summed
//! back perfectly; only the band that exceeds the threshold is touched, which
//! keeps non-sibilant material intact. A very low sample rate cannot fit the
//! 9 kHz upper edge, so the low-pass is dropped and the band becomes a high-pass
//! at the centre. Non-finite settings fall back to the documented defaults, and
//! samples are clamped to `±16` (non-finite samples become silence), so the
//! output is always finite.

use crate::biquad::Biquad;
use crate::util::{sanitize_amount, sanitize_sample};

/// Settings for one de-ess pass (CLN-06).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeEssSettings {
    /// Band-split centre in Hz, `4000..=9000` (CLN-06 range). Default 4500.
    pub center_hz: f32,
    /// De-essing depth `0..=100`, `0` is an exact no-op. Default 40.
    pub amount: f32,
}

impl Default for DeEssSettings {
    fn default() -> Self {
        Self {
            center_hz: 4500.0,
            amount: 40.0,
        }
    }
}

/// De-ess mono `f32` samples.
///
/// Length is preserved; empty input returns empty; the output is always finite
/// and non-finite samples are treated as silence.
pub fn de_ess(input: &[f32], sample_rate: u32, settings: DeEssSettings) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    let defaults = DeEssSettings::default();
    let amount = sanitize_amount(settings.amount, defaults.amount);
    if amount <= 0.0 || sample_rate == 0 {
        return input.to_vec();
    }

    let sample_rate_f = sample_rate as f32;
    let max_freq = 0.45 * sample_rate_f;
    let requested_center = if settings.center_hz.is_finite() {
        settings.center_hz.clamp(4000.0, 9000.0)
    } else {
        defaults.center_hz
    };
    let center = requested_center.min(max_freq);
    let upper = (center * 2.0).min(max_freq);

    let mut high = Biquad::high_pass(sample_rate_f, center, std::f64::consts::FRAC_1_SQRT_2);
    let mut low = if upper > center * 1.4 {
        Some(Biquad::low_pass(
            sample_rate_f,
            upper,
            std::f64::consts::FRAC_1_SQRT_2,
        ))
    } else {
        None
    };

    let peak = input.iter().fold(0.0f32, |max, &sample| {
        max.max(sanitize_sample(sample).abs())
    });
    let threshold = (peak * 0.15).clamp(1e-4, 0.25);

    let attack = (-1.0 / (0.001 * sample_rate_f)).exp();
    let release = (-1.0 / (0.050 * sample_rate_f)).exp();
    let wet = amount / 100.0;
    let ratio = 2.0 + wet * 18.0;

    let mut envelope = 0.0f32;
    let mut out = Vec::with_capacity(input.len());
    for &sample in input {
        let sample = sanitize_sample(sample);
        let mut band = high.process(sample);
        if let Some(filter) = low.as_mut() {
            band = filter.process(band);
        }

        let level = band.abs();
        let coeff = if level > envelope { attack } else { release };
        envelope = coeff * envelope + (1.0 - coeff) * level;

        let gain = if envelope > threshold {
            let over_db = 20.0 * (envelope / threshold).log10();
            let gain_db = -over_db * (1.0 - 1.0 / ratio);
            10f32.powf(gain_db / 20.0)
        } else {
            1.0
        };

        let reduction = (1.0 - gain) * wet;
        out.push(sample - reduction * band);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{DeEssSettings, de_ess};

    #[test]
    fn zero_amount_is_identity() {
        let input: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.05).sin()).collect();
        let settings = DeEssSettings {
            amount: 0.0,
            ..DeEssSettings::default()
        };
        assert_eq!(de_ess(&input, 48_000, settings), input);
    }

    #[test]
    fn default_matches_spec() {
        let d = DeEssSettings::default();
        assert_eq!(d.center_hz, 4500.0);
        assert_eq!(d.amount, 40.0);
    }
}

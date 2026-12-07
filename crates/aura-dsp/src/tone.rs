//! Pro voice tone: a High-Pass rumble filter and a 3-band Voice Tone EQ (Slice 9).
//!
//! # High-pass
//!
//! Two cascaded 2nd-order Butterworth high-passes (`Q = 0.70710678`) give a
//! 24 dB/octave roll-off that removes desk thumps and AC rumble while leaving the
//! speech band alone. The cutoff is offered as `60 / 80 / 100 Hz` and clamped to
//! `20..=300 Hz` here, so a hand-edited project file cannot ask for anything
//! exotic. A biquad starts at rest, so pure silence stays bit-exact silence.
//!
//! # Voice tone
//!
//! Three standard RBJ bands, each independent and each skipped when its gain is
//! zero:
//!
//! * **Warmth** — low shelf at 180 Hz.
//! * **Presence** — peaking EQ at 3.2 kHz, `Q = 1.0`.
//! * **Air** — high shelf at 9 kHz.
//!
//! Gains are clamped to `-6..=6 dB` and non-finite values fall back to `0 dB`.

use crate::biquad::Biquad;
use crate::util::sanitize_sample;

/// The High-Pass cutoffs the Cleanup sheet offers, in Hz.
pub const HIGH_PASS_CHOICES_HZ: [u16; 3] = [60, 80, 100];

/// The High-Pass cutoff a fresh sheet uses, in Hz.
pub const DEFAULT_HIGH_PASS_HZ: u16 = 80;

/// Lowest Voice Tone band gain, in dB.
pub const TONE_MIN_DB: f32 = -6.0;

/// Highest Voice Tone band gain, in dB.
pub const TONE_MAX_DB: f32 = 6.0;

/// Warmth band centre (low shelf), in Hz.
const WARMTH_HZ: f32 = 180.0;

/// Presence band centre (peaking EQ), in Hz.
const PRESENCE_HZ: f32 = 3_200.0;

/// Presence band quality.
const PRESENCE_Q: f64 = 1.0;

/// Air band centre (high shelf), in Hz.
const AIR_HZ: f32 = 9_000.0;

/// Shelf slope `S` for both shelving bands (the classic RBJ shelf).
const SHELF_SLOPE: f64 = 1.0;

/// 2nd-order Butterworth `Q` (0.70710678).
const BUTTERWORTH_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;

/// Low end of the accepted High-Pass cutoff, in Hz.
const HIGH_PASS_MIN_HZ: f32 = 20.0;

/// High end of the accepted High-Pass cutoff, in Hz.
const HIGH_PASS_MAX_HZ: f32 = 300.0;

/// A gain this close to zero is skipped instead of running an identity filter.
const GAIN_EPSILON: f32 = 1e-4;

/// The three Voice Tone band gains (Slice 9). `Default` is flat: every band off.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ToneSettings {
    /// Low-shelf at 180 Hz (`-6.0..=6.0 dB`).
    pub warmth_db: f32,
    /// Peaking EQ at 3200 Hz, Q = 1.0 (`-6.0..=6.0 dB`).
    pub presence_db: f32,
    /// High-shelf at 9000 Hz (`-6.0..=6.0 dB`).
    pub air_db: f32,
}

/// Clamp one band gain into `TONE_MIN_DB..=TONE_MAX_DB`, silence-on-NaN.
fn clamp_gain(gain_db: f32) -> f32 {
    if gain_db.is_finite() {
        gain_db.clamp(TONE_MIN_DB, TONE_MAX_DB)
    } else {
        0.0
    }
}

/// Two cascaded 2nd-order Butterworth high-pass biquads (24 dB/oct, Q = 0.70710678)
/// at `cutoff_hz` (clamped to `20.0..=300.0`). Pure silence stays bit-exact silence.
pub fn high_pass(input: &[f32], sample_rate: u32, cutoff_hz: f32) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    let cutoff = if cutoff_hz.is_finite() {
        cutoff_hz.clamp(HIGH_PASS_MIN_HZ, HIGH_PASS_MAX_HZ)
    } else {
        f32::from(DEFAULT_HIGH_PASS_HZ)
    };
    if sample_rate == 0 {
        return input.iter().copied().map(sanitize_sample).collect();
    }
    let rate = sample_rate as f32;
    let mut first = Biquad::high_pass(rate, cutoff, BUTTERWORTH_Q);
    let mut second = Biquad::high_pass(rate, cutoff, BUTTERWORTH_Q);
    let mut out = Vec::with_capacity(input.len());
    for &raw in input {
        let staged = first.process(sanitize_sample(raw));
        // Two zero inputs through two resting biquads are exactly zero.
        out.push(second.process(staged));
    }
    out
}

/// 3-band voice tone shaper (Warmth 180 Hz low-shelf, Presence 3.2 kHz peak, Air 9 kHz high-shelf).
///
/// Each band is skipped when its gain is zero, gains are clamped to
/// `-6..=6 dB`, length is preserved and pure silence stays bit-exact silence.
pub fn voice_tone(input: &[f32], sample_rate: u32, settings: ToneSettings) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    let warmth = clamp_gain(settings.warmth_db);
    let presence = clamp_gain(settings.presence_db);
    let air = clamp_gain(settings.air_db);
    let mut out: Vec<f32> = input.iter().copied().map(sanitize_sample).collect();
    if sample_rate == 0 {
        return out;
    }
    let rate = sample_rate as f32;

    if warmth.abs() >= GAIN_EPSILON {
        let mut shelf = Biquad::low_shelf(rate, WARMTH_HZ, warmth, SHELF_SLOPE);
        for sample in &mut out {
            *sample = shelf.process(*sample);
        }
    }
    if presence.abs() >= GAIN_EPSILON {
        let mut peak = Biquad::peaking_eq(rate, PRESENCE_HZ, presence, PRESENCE_Q);
        for sample in &mut out {
            *sample = peak.process(*sample);
        }
    }
    if air.abs() >= GAIN_EPSILON {
        let mut shelf = Biquad::high_shelf(rate, AIR_HZ, air, SHELF_SLOPE);
        for sample in &mut out {
            *sample = shelf.process(*sample);
        }
    }

    // A pathological input can never leave a non-finite sample behind.
    for sample in &mut out {
        if !sample.is_finite() {
            *sample = 0.0;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAU: f32 = std::f32::consts::TAU;

    /// Amplitude of `freq` in `samples[start..start + len]`, by sine/cosine correlation.
    ///
    /// The windows the tests use hold whole cycles of every measured tone, so the
    /// components are orthogonal and this reads each one's amplitude exactly.
    fn amplitude_at(samples: &[f32], rate: f32, freq: f32, start: usize, len: usize) -> f32 {
        let window = &samples[start..start + len];
        let mut sin_sum = 0.0_f64;
        let mut cos_sum = 0.0_f64;
        for (index, &sample) in window.iter().enumerate() {
            let phase = std::f64::consts::TAU * f64::from(freq) * index as f64 / f64::from(rate);
            sin_sum += f64::from(sample) * phase.sin();
            cos_sum += f64::from(sample) * phase.cos();
        }
        ((2.0 / window.len() as f64) * sin_sum.hypot(cos_sum)) as f32
    }

    #[test]
    fn high_pass_attenuates_30hz_rumble_and_preserves_speech_band() {
        let rate = 48_000u32;
        let len = 24_000;
        let input: Vec<f32> = (0..len)
            .map(|index| {
                let t = index as f32 / rate as f32;
                let rumble = (TAU * 30.0 * t).sin() * 0.5;
                let speech = (TAU * 1_000.0 * t).sin() * 0.5;
                rumble + speech
            })
            .collect();

        let out = high_pass(&input, rate, 80.0);
        assert_eq!(out.len(), input.len(), "length is preserved");
        assert!(
            out.iter().all(|sample| sample.is_finite()),
            "the output is always finite"
        );

        // 0.1 s past the transient: 3 whole 30 Hz cycles and 100 whole 1 kHz cycles.
        let (start, window) = (4_800, 4_800);
        let before_rumble = amplitude_at(&input, rate as f32, 30.0, start, window);
        let after_rumble = amplitude_at(&out, rate as f32, 30.0, start, window);
        let before_speech = amplitude_at(&input, rate as f32, 1_000.0, start, window);
        let after_speech = amplitude_at(&out, rate as f32, 1_000.0, start, window);

        assert!(
            before_rumble > 0.4,
            "the test signal must actually carry rumble, got {before_rumble}"
        );
        assert!(
            after_rumble < 0.1 * before_rumble,
            "30 Hz rumble should drop by at least 20 dB, {before_rumble} -> {after_rumble}"
        );
        assert!(
            (after_speech - before_speech).abs() < 0.05 * before_speech,
            "the 1 kHz speech band should survive, {before_speech} -> {after_speech}"
        );
    }

    #[test]
    fn voice_tone_boosts_warmth_presence_and_air_and_keeps_silence_silent() {
        let rate = 48_000u32;
        let len = 24_000;
        let bands = [180.0_f32, 3_200.0, 9_000.0];
        let input: Vec<f32> = (0..len)
            .map(|index| {
                let t = index as f32 / rate as f32;
                bands.iter().map(|freq| (TAU * freq * t).sin() * 0.2).sum()
            })
            .collect();

        let settings = ToneSettings {
            warmth_db: TONE_MAX_DB,
            presence_db: TONE_MAX_DB,
            air_db: TONE_MAX_DB,
        };
        let out = voice_tone(&input, rate, settings);
        assert_eq!(out.len(), input.len(), "length is preserved");
        assert!(out.iter().all(|sample| sample.is_finite()));

        // 0.1 s past the transient: whole cycles of 180 Hz, 3.2 kHz and 9 kHz.
        let (start, window) = (2_400, 4_800);
        for freq in bands {
            let before = amplitude_at(&input, rate as f32, freq, start, window);
            let after = amplitude_at(&out, rate as f32, freq, start, window);
            assert!(
                after > before * 1.05,
                "{freq} Hz should be boosted at +6 dB, {before} -> {after}"
            );
        }

        // Pure silence stays bit-exact silence, even with every band at full gain.
        let silent = voice_tone(&vec![0.0_f32; 1_000], rate, settings);
        assert!(silent.iter().all(|sample| *sample == 0.0));

        // Non-finite input is sanitised rather than poisoning the output.
        let dirty = voice_tone(&[f32::NAN, 0.5, f32::INFINITY], rate, settings);
        assert!(dirty.iter().all(|sample| sample.is_finite()));

        // A flat setting is an exact copy, so an off row costs nothing.
        let flat = voice_tone(&input, rate, ToneSettings::default());
        assert_eq!(flat, input);
    }
}

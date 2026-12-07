//! Voice leveler: gentle RMS compressor that evens out quiet and loud phrases.
//!
//! # Algorithm
//!
//! Computes the active-speech RMS of the buffer (ignoring silence below
//! `-55 dBFS`), tracks a smooth RMS envelope (`15 ms` attack, `180 ms` release),
//! and gently pulls phrases toward that active target while gating silence so
//! room tone between sentences is never amplified.
//!
//! `amount` (`0..=100`, default `40`) scales the compression ratio from `1:1`
//! (`0` is a byte-exact no-op) up to `3.5:1` (`100`). Per-sample gain changes
//! are bounded to `[-12 dB, +9 dB]` so transients and quiet pauses stay natural.

use crate::util::{sanitize_amount, sanitize_sample};

/// Default leveler amount (`0..=100`).
pub const DEFAULT_LEVELER_AMOUNT: f32 = 40.0;

/// Linear amplitude corresponding to `-55 dBFS`; frames quieter than this are
/// treated as room-tone silence and are not boosted upward.
const GATE_THRESHOLD: f32 = 0.001_778_28; // 10^(-55/20)
/// Maximum upward lift in dB (prevents pumping on faint breath/noise).
const MAX_BOOST_DB: f32 = 9.0;
/// Maximum downward reduction in dB.
const MAX_CUT_DB: f32 = -12.0;

/// Settings for one voice-leveler pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelerSettings {
    /// Leveling strength `0..=100`; `0` is an exact no-op. Default `40`.
    pub amount: f32,
}

impl Default for LevelerSettings {
    fn default() -> Self {
        Self {
            amount: DEFAULT_LEVELER_AMOUNT,
        }
    }
}

/// Even out quiet and loud speech phrases in mono `f32` samples.
///
/// Length is preserved, empty input returns empty, pure silence stays bit-exact
/// silence, and the output is always finite.
pub fn voice_leveler(input: &[f32], sample_rate: u32, settings: LevelerSettings) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    let amount = sanitize_amount(settings.amount, DEFAULT_LEVELER_AMOUNT);
    if amount <= 0.0 || sample_rate == 0 {
        return input.to_vec();
    }

    // Measure the active-speech RMS over 20 ms blocks above the silence gate so
    // long pauses do not pull the target level down.
    let block_len = ((sample_rate as usize) / 50).max(1);
    let mut active_energy = 0.0_f64;
    let mut active_samples = 0usize;
    let mut all_zero = true;

    for chunk in input.chunks(block_len) {
        let mut sum_sq = 0.0_f64;
        for &raw in chunk {
            let s = sanitize_sample(raw);
            if s != 0.0 {
                all_zero = false;
            }
            sum_sq += f64::from(s) * f64::from(s);
        }
        let block_rms = (sum_sq / chunk.len() as f64).sqrt() as f32;
        if block_rms >= GATE_THRESHOLD {
            active_energy += sum_sq;
            active_samples += chunk.len();
        }
    }

    if all_zero {
        return vec![0.0; input.len()];
    }
    if active_samples == 0 {
        // Entire take sits below the silence gate: pass sanitized samples unchanged.
        return input.iter().map(|&s| sanitize_sample(s)).collect();
    }

    let target_rms = ((active_energy / active_samples as f64).sqrt() as f32).clamp(0.01, 0.5);
    let wet = amount / 100.0;
    // Compression strength in 0..=1: 0 = 1:1 (no-op), 1 = ~3.5:1 (0.714 reduction of deviation).
    let ratio = 1.0 + wet * 2.5;
    let slope = 1.0 - 1.0 / ratio;

    let sr = sample_rate as f32;
    let env_attack = (-1.0 / (0.015 * sr)).exp();
    let env_release = (-1.0 / (0.180 * sr)).exp();
    let gain_smooth = (-1.0 / (0.025 * sr)).exp();

    let mut env_sq = (target_rms * target_rms) as f64;
    let mut current_gain = 1.0_f32;
    let mut out = Vec::with_capacity(input.len());

    for &raw in input {
        let sample = sanitize_sample(raw);
        let sq = f64::from(sample) * f64::from(sample);
        let coeff = if sq > env_sq {
            f64::from(env_attack)
        } else {
            f64::from(env_release)
        };
        env_sq = coeff * env_sq + (1.0 - coeff) * sq;
        let env = env_sq.sqrt() as f32;

        let desired_gain = if env > GATE_THRESHOLD {
            // Softly ramp in upward/downward leveling right above the gate so
            // breathy tails don't step abruptly.
            let gate_blend = ((env - GATE_THRESHOLD) / (GATE_THRESHOLD * 3.0)).clamp(0.0, 1.0);
            let diff_db = 20.0 * (env / target_rms).log10();
            let gain_db = (-diff_db * slope * gate_blend).clamp(MAX_CUT_DB, MAX_BOOST_DB);
            10_f32.powf(gain_db / 20.0)
        } else {
            1.0
        };

        current_gain = gain_smooth * current_gain + (1.0 - gain_smooth) * desired_gain;
        out.push(sanitize_sample(sample * current_gain));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    #[test]
    fn zero_amount_is_identity() {
        let input: Vec<f32> = (0..4_800).map(|i| (i as f32 * 0.03).sin() * 0.4).collect();
        let out = voice_leveler(&input, 48_000, LevelerSettings { amount: 0.0 });
        assert_eq!(out, input);
    }

    #[test]
    fn silence_stays_bit_exact_zero() {
        let input = vec![0.0_f32; 4_800];
        let out = voice_leveler(&input, 48_000, LevelerSettings { amount: 80.0 });
        assert_eq!(out, input);
    }

    #[test]
    fn reduces_gap_between_quiet_and_loud_phrases() {
        let sr = 48_000;
        let mut input = Vec::with_capacity(sr * 2);
        // First second: loud phrase (0.6 peak); second second: quiet phrase (0.08 peak).
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            input.push(0.6 * (std::f32::consts::TAU * 300.0 * t).sin());
        }
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            input.push(0.08 * (std::f32::consts::TAU * 300.0 * t).sin());
        }

        let out = voice_leveler(&input, sr as u32, LevelerSettings { amount: 70.0 });
        assert_eq!(out.len(), input.len());

        let before_ratio =
            rms(&input[sr / 4..sr * 3 / 4]) / rms(&input[sr + sr / 4..sr + sr * 3 / 4]);
        let after_ratio = rms(&out[sr / 4..sr * 3 / 4]) / rms(&out[sr + sr / 4..sr + sr * 3 / 4]);
        assert!(
            after_ratio < before_ratio * 0.65,
            "expected dynamic ratio to shrink: before {before_ratio:.2}, after {after_ratio:.2}"
        );
    }
}

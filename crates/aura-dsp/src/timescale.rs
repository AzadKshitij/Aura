//! Natural-pitch speech time-scaling (Slice 7: playback speed `1×`–`2×`).
//!
//! Scanning a 30-minute take at `1.5×` must not turn the voice into a chipmunk, so
//! speed is playback-only view state that runs through a Hann-windowed WSOLA
//! (Waveform Similarity Overlap-Add) stretcher: neighbouring synthesis frames are
//! nudged by up to a quarter hop to the offset whose waveform best continues the
//! previous one, then cross-faded with 50% overlapping Hann windows. The result
//! keeps the speaker's pitch, is deterministic, and never allocates inside a
//! per-sample loop.
//!
//! Pure DSP: no device, no project, no `unsafe`. The output holds only finite
//! samples because every sample is sanitised with [`crate::util::sanitize_sample`].

use std::f64::consts::PI;

use crate::util::sanitize_sample;

/// The playback speeds the Edit transport offers (`1×`, `1.25×`, `1.5×`, `2×`).
pub const PLAYBACK_RATES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];

/// Time-scale mono `samples` by `rate` (e.g. `1.25`, `1.5`, `2.0`) while preserving
/// voice pitch using Hann-windowed WSOLA.
///
/// - `rate <= 1.01` or a non-finite `rate` returns `samples` unchanged.
/// - `rate` is clamped to `1.0..=2.0`.
/// - An empty buffer, or one shorter than two windows, falls back to a copy
///   instead of panicking.
/// - The output length is `(samples.len() as f64 / rate as f64).round()`, at least
///   one sample.
pub fn time_scale_speech(samples: &[f32], sample_rate: u32, rate: f32) -> Vec<f32> {
    if samples.is_empty() || !rate.is_finite() || rate <= 1.01 {
        return samples.to_vec();
    }
    let rate = rate.clamp(1.0, 2.0);

    // 24 ms analysis window, forced even so the 50% overlap stays on sample
    // boundaries; clamped so odd sample rates stay inside a sane range.
    let win = ((sample_rate as usize).saturating_mul(24) / 1000).clamp(64, 2048) & !1;
    if samples.len() < win.saturating_mul(2) {
        return samples.to_vec();
    }
    let hop = win / 2;
    let delta = hop / 2;
    let window: Vec<f32> = (0..win)
        .map(|index| 0.5 * (1.0 - (2.0 * PI * index as f64 / win as f64).cos()) as f32)
        .collect();

    let target_len = ((samples.len() as f64) / f64::from(rate)).round().max(1.0) as usize;
    let mut out = vec![0.0_f32; target_len];

    // The first window is the take's own head, weighted by the rising half of the
    // Hann window, so the output starts at silence rather than a step.
    for (slot, (source, gain)) in out.iter_mut().zip(samples.iter().zip(&window)) {
        *slot = *source * *gain;
    }

    let mut previous_start = 0_usize;
    let mut out_pos = hop;
    while out_pos < target_len {
        let natural = ((out_pos as f64) * f64::from(rate)).round() as usize;
        let reference = previous_start + hop;
        let (best, available) = best_continuation(samples, reference, natural, win, hop, delta);
        let count = available.min(target_len - out_pos);
        if count == 0 {
            // The search fell off the end of the take: nothing left to overlap-add.
            break;
        }
        for (slot, (source, gain)) in out[out_pos..out_pos + count]
            .iter_mut()
            .zip(samples[best..best + count].iter().zip(&window))
        {
            *slot += *source * *gain;
        }
        previous_start = best;
        out_pos += hop;
    }

    for sample in &mut out {
        *sample = sanitize_sample(*sample);
    }
    out
}

/// Pick the candidate start near `natural` whose window best continues the
/// reference frame at `reference` (normalised cross-correlation).
///
/// Returns `(start, available)`: the chosen offset (offset `0` when the reference
/// or every candidate is silent/decorrelated) and how many samples of the window
/// can be read from it without leaving `samples`.
fn best_continuation(
    samples: &[f32],
    reference: usize,
    natural: usize,
    win: usize,
    hop: usize,
    delta: usize,
) -> (usize, usize) {
    let Some(reference_slice) = samples.get(reference..reference + hop) else {
        return (natural, 0);
    };
    let reference_energy: f64 = reference_slice
        .iter()
        .map(|&sample| f64::from(sample).powi(2))
        .sum();

    let mut best = natural;
    let mut best_score = 0.0_f64;
    if reference_energy > 1e-12 && natural + hop <= samples.len() {
        let mut offset = -(delta as i64);
        while offset <= delta as i64 {
            let candidate = natural as i64 + offset;
            if candidate >= 0 {
                let start = candidate as usize;
                if let Some(candidate_slice) = samples.get(start..start + hop) {
                    let mut correlation = 0.0_f64;
                    let mut energy = 0.0_f64;
                    for (&a, &b) in reference_slice.iter().zip(candidate_slice) {
                        let a = f64::from(a);
                        let b = f64::from(b);
                        correlation += a * b;
                        energy += b * b;
                    }
                    if energy > 1e-12 {
                        let score = correlation / (reference_energy * energy).sqrt();
                        // Only a positive correlation continues the frame; a silent
                        // or inverted candidate keeps offset 0.
                        if score > best_score {
                            best_score = score;
                            best = start;
                        }
                    }
                }
            }
            offset += 2;
        }
    }

    (best, win.min(samples.len().saturating_sub(best)))
}

#[cfg(test)]
mod tests {
    use super::{PLAYBACK_RATES, time_scale_speech};

    const RATE: u32 = 48_000;

    fn sine(len: usize, freq: f64) -> Vec<f32> {
        (0..len)
            .map(|index| {
                (std::f64::consts::TAU * freq * index as f64 / f64::from(RATE)).sin() as f32
            })
            .collect()
    }

    /// Frequency estimated by counting sign changes across `start..end`.
    fn crossing_frequency(samples: &[f32], start: usize, end: usize) -> f64 {
        let slice = &samples[start.min(samples.len())..end.min(samples.len())];
        let crossings = slice
            .windows(2)
            .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
            .count();
        crossings as f64 * f64::from(RATE) / (2.0 * slice.len() as f64)
    }

    #[test]
    fn time_scale_1x_is_identity() {
        let input = sine(4_800, 220.0);
        assert_eq!(time_scale_speech(&input, RATE, 1.0), input);
        assert_eq!(
            time_scale_speech(&input, RATE, 0.98),
            input,
            "slower-than-real-time speed is not stretched"
        );
        assert_eq!(
            time_scale_speech(&input, RATE, f32::NAN),
            input,
            "a non-finite rate is a copy"
        );
    }

    #[test]
    fn time_scale_2x_halves_length_and_preserves_pitch_period() {
        let input = sine(24_000, 220.0);
        let out = time_scale_speech(&input, RATE, 2.0);

        assert!(
            (out.len() as f64 - 12_000.0).abs() <= 1.0,
            "2× halves the length, got {}",
            out.len()
        );
        assert!(out.iter().all(|sample| sample.is_finite()));
        let frequency = crossing_frequency(&out, 2_000, 10_000);
        assert!(
            (frequency - 220.0).abs() <= 11.0,
            "pitch must stay near 220 Hz, measured {frequency:.1} Hz"
        );
    }

    #[test]
    fn time_scale_silence_stays_silent() {
        let out = time_scale_speech(&[0.0; 24_000], RATE, 1.5);
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|&sample| sample == 0.0));

        assert!(time_scale_speech(&[], RATE, 2.0).is_empty());
        assert_eq!(
            time_scale_speech(&[0.5; 32], RATE, 2.0).len(),
            32,
            "a buffer shorter than two windows falls back safely"
        );
    }

    #[test]
    fn playback_rates_are_the_transport_ladder() {
        assert_eq!(PLAYBACK_RATES, [1.0, 1.25, 1.5, 2.0]);
    }
}

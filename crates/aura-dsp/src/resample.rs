//! The app's single resampler: deterministic, zero-phase, exact length.
//!
//! Downsampling is band-limited before it decimates: a zero-phase,
//! forward-backward Blackman-windowed sinc FIR is run at the destination
//! Nyquist, which removes the content that would alias and cancels the FIR's
//! group delay so the result stays aligned with the input. Both directions then
//! interpolate with Catmull–Rom, because upsampling adds no new band and needs no
//! filter. The output is always exactly the requested length, is stable across
//! runs, and is used by the denoiser's 48 kHz conversion and by audio import.

/// Length of the anti-alias FIR. Odd so it can be symmetric.
const LOWPASS_TAPS: usize = 63;

/// Output length for a rate change, rounded to the nearest sample.
pub fn scaled_len(len: usize, from: u32, to: u32) -> usize {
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
pub fn resample_to(input: &[f32], target_len: usize) -> Vec<f32> {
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

#[cfg(test)]
mod tests {
    use super::{resample_to, scaled_len};

    fn speech_like(len: usize) -> Vec<f32> {
        (0..len)
            .map(|index| (index as f32 * 0.01).sin() * 0.5)
            .collect()
    }

    #[test]
    fn output_length_is_always_the_request() {
        let input = speech_like(480);
        assert!(resample_to(&input, 0).is_empty());
        assert_eq!(resample_to(&input, 480).len(), 480);
        assert_eq!(resample_to(&input, 240).len(), 240);
        assert_eq!(resample_to(&input, 1_000).len(), 1_000);
        assert_eq!(resample_to(&[], 64).len(), 64);
        assert!(resample_to(&[], 0).is_empty());
    }

    #[test]
    fn downsampling_48k_to_24k_keeps_length_and_is_finite() {
        let input = speech_like(4_800);
        let target = scaled_len(input.len(), 48_000, 24_000);
        assert_eq!(target, 2_400);

        let out = resample_to(&input, target);
        assert_eq!(out.len(), input.len() / 2);
        assert!(out.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn constant_signal_stays_constant() {
        let input = vec![0.5_f32; 4_800];
        let out = resample_to(&input, 2_400);
        assert_eq!(out.len(), 2_400);
        // The zero-padded FIR edges droop; the body must stay at the input level.
        for &sample in &out[100..2_300] {
            assert!((sample - 0.5).abs() < 1e-3, "sample {sample}");
        }
    }

    #[test]
    fn scaled_len_rounds_to_nearest() {
        assert_eq!(scaled_len(0, 48_000, 24_000), 0);
        assert_eq!(scaled_len(4_800, 48_000, 24_000), 2_400);
        assert_eq!(scaled_len(4_800, 24_000, 48_000), 9_600);
        assert_eq!(scaled_len(3, 2, 1), 2);
        assert_eq!(scaled_len(5, 2, 1), 3);
    }
}

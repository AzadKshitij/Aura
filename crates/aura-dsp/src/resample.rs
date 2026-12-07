//! The app's single resampler: deterministic, band-limited, exact length.
//!
//! Backed by `rubato`'s windowed-sinc resampler (`Async::new_sinc`), which
//! handles both upsampling and band-limited downsampling at arbitrary ratios
//! while `process_all_into_buffer` trims the filter's group delay so the output
//! stays aligned with the input. The output is always exactly the requested
//! length, is stable across runs, and is used by the denoiser's 48 kHz
//! conversion and by audio import.

use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction};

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
/// Uses `rubato`'s windowed-sinc resampler with automatic group-delay trimming
/// (`process_all_into_buffer`). Deterministic, exact-length, and keeps pure
/// silence at pure silence.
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
    if input.iter().all(|&sample| sample == 0.0) {
        return vec![0.0; target_len];
    }
    if input.len() == 1 {
        return vec![input[0]; target_len];
    }

    let ratio = target_len as f64 / input.len() as f64;
    let chunk_size = input.len().min(1024);
    let params = SincInterpolationParameters::new(64, WindowFunction::BlackmanHarris2);
    let mut resampler =
        Async::<f32>::new_sinc(ratio, 1.0, &params, chunk_size, 1, FixedAsync::Input)
            .expect("valid positive finite resample ratio and chunk size");

    let needed_len = resampler.process_all_needed_output_len(input.len());
    let mut output = vec![0.0_f32; needed_len];
    let in_adapter =
        InterleavedSlice::new(input, 1, input.len()).expect("mono input slice matches frame count");
    let mut out_adapter = InterleavedSlice::new_mut(&mut output, 1, needed_len)
        .expect("mono output slice matches frame count");

    let (_consumed, produced) = resampler
        .process_all_into_buffer(&in_adapter, &mut out_adapter, input.len(), None)
        .expect("rubato resample succeeds for matched buffers");

    output.truncate(produced.min(target_len));
    if output.len() < target_len {
        output.resize(target_len, 0.0);
    }
    output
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

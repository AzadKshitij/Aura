//! CLN-07 / EXP-05: integrated loudness normalization (EBU R128 / ITU-R BS.1770)
//! with a lookahead true-peak limiter capped at `-1.0 dBTP`.
//!
//! Uses `ebur128` for integrated loudness (`Mode::I`) and 4× oversampled true
//! peak (`Mode::TRUE_PEAK`). Makeup gain is bounded to `±24 dB` and followed by
//! a smooth `5 ms` lookahead limiter (`50 ms` release) plus an exact `ebur128`
//! true-peak safety trim so inter-sample peaks never exceed `-1.0 dBTP`.

use ebur128::{EbuR128, Mode};

use crate::util::sanitize_sample;

/// True-peak ceiling from CLN-07 (`-1.0 dBTP`).
pub const TRUE_PEAK_CEILING_DBTP: f32 = -1.0;

/// Linear amplitude for `-1.0 dBTP`.
const TRUE_PEAK_CEILING_LINEAR: f32 = 0.891_250_94; // 10^(-1.0 / 20.0)

/// Internal limiter threshold set 0.05 dB below `-1.0 dBTP` so ordinary
/// inter-sample peaks stay beneath the ceiling without needing a broad trim.
const LIMITER_CEILING_LINEAR: f32 = 0.886_135_2; // 10^(-1.05 / 20.0)

/// Maximum makeup gain or attenuation in dB so faint room noise cannot be
/// amplified to full scale.
const MAX_MAKEUP_DB: f64 = 24.0;

/// Loudness target presets from CLN-07 (`-14 / -16 / -23 LUFS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoudnessTarget {
    /// `-14 LUFS` — streaming and video (YouTube, Spotify).
    Lufs14,
    /// `-16 LUFS` — podcasts and spoken word (default).
    #[default]
    Lufs16,
    /// `-23 LUFS` — EBU R128 broadcast standard.
    Lufs23,
}

impl LoudnessTarget {
    /// Target integrated loudness in LUFS.
    pub const fn lufs(self) -> f64 {
        match self {
            Self::Lufs14 => -14.0,
            Self::Lufs16 => -16.0,
            Self::Lufs23 => -23.0,
        }
    }

    /// Human-readable label with the design's minus sign.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lufs14 => "-14 LUFS",
            Self::Lufs16 => "-16 LUFS",
            Self::Lufs23 => "-23 LUFS",
        }
    }
}

/// Measured integrated loudness and true peak of a mono buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessMeasurement {
    /// EBU R128 integrated loudness in LUFS.
    pub integrated_lufs: f64,
    /// 4× oversampled true peak in dBTP (`-inf` for silence).
    pub true_peak_dbtp: f64,
}

/// Measure integrated loudness (LUFS) and true peak (dBTP) of mono `f32` samples.
///
/// Returns `None` for empty audio, a zero sample rate, pure silence, or clips
/// too quiet/short for EBU R128 gating to produce a finite integrated value.
pub fn measure_loudness(input: &[f32], sample_rate: u32) -> Option<LoudnessMeasurement> {
    if input.is_empty() || sample_rate == 0 {
        return None;
    }
    let mut meter = EbuR128::new(1, sample_rate, Mode::I | Mode::TRUE_PEAK).ok()?;
    let mut chunk_buf = [0.0_f32; 4096];
    for chunk in input.chunks(chunk_buf.len()) {
        for (dst, &src) in chunk_buf.iter_mut().zip(chunk.iter()) {
            *dst = sanitize_sample(src);
        }
        meter.add_frames_f32(&chunk_buf[..chunk.len()]).ok()?;
    }

    let integrated_lufs = meter.loudness_global().ok()?;
    if !integrated_lufs.is_finite() {
        return None;
    }
    let tp_linear = meter.true_peak(0).ok().unwrap_or(0.0);
    let true_peak_dbtp = if tp_linear > 0.0 {
        20.0 * tp_linear.log10()
    } else {
        f64::NEG_INFINITY
    };

    Some(LoudnessMeasurement {
        integrated_lufs,
        true_peak_dbtp,
    })
}

/// Measure only the 4× oversampled true peak (linear amplitude) via `ebur128`.
fn measure_true_peak_linear(input: &[f32], sample_rate: u32) -> Option<f64> {
    if input.is_empty() || sample_rate == 0 {
        return None;
    }
    let mut meter = EbuR128::new(1, sample_rate, Mode::TRUE_PEAK).ok()?;
    meter.add_frames_f32(input).ok()?;
    meter.true_peak(0).ok()
}

/// Normalize mono `f32` samples to `target` LUFS with a `-1.0 dBTP` true-peak
/// lookahead limiter (CLN-07).
///
/// Length is preserved, pure silence stays bit-exact silence, and the output is
/// always finite.
pub fn normalize_loudness(input: &[f32], sample_rate: u32, target: LoudnessTarget) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    if sample_rate == 0 {
        return input.to_vec();
    }

    let sanitized: Vec<f32> = input.iter().map(|&s| sanitize_sample(s)).collect();
    if sanitized.iter().all(|&s| s == 0.0) {
        return vec![0.0; sanitized.len()];
    }

    // Prefer EBU R128 integrated loudness; for very short clips (< 400 ms) where
    // gating has no blocks, fall back to an RMS estimate so previews still react.
    let current_lufs = measure_loudness(&sanitized, sample_rate)
        .map(|m| m.integrated_lufs)
        .or_else(|| rms_lufs_fallback(&sanitized));

    let Some(current_lufs) = current_lufs else {
        return sanitized;
    };

    let gain_db = (target.lufs() - current_lufs).clamp(-MAX_MAKEUP_DB, MAX_MAKEUP_DB);
    let gain = 10_f64.powf(gain_db / 20.0) as f32;

    // Applied in the sanitised buffer itself: the limiter below already needs a
    // second whole-take buffer, so a third copy here would be the peak (D-37,
    // slice 17B).
    let mut gained = sanitized;
    for sample in &mut gained {
        *sample *= gain;
    }

    // Smooth lookahead limiter keeps transients clean and prevents hard clipping.
    apply_lookahead_limiter(&mut gained, sample_rate, LIMITER_CEILING_LINEAR);

    // Verify 4× oversampled true peak with `ebur128` and trim if any inter-sample
    // peak still edges past `-1.0 dBTP`.
    if let Some(tp) = measure_true_peak_linear(&gained, sample_rate)
        && tp > f64::from(TRUE_PEAK_CEILING_LINEAR)
        && tp.is_finite()
    {
        let trim = (f64::from(TRUE_PEAK_CEILING_LINEAR) / tp) as f32;
        for sample in &mut gained {
            *sample *= trim;
        }
    }

    gained
}

fn rms_lufs_fallback(samples: &[f32]) -> Option<f64> {
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum_sq / samples.len() as f64).sqrt();
    if rms <= 1e-6 {
        None
    } else {
        Some(20.0 * rms.log10() - 0.691)
    }
}

/// Zero-latency (aligned) `5 ms` lookahead peak limiter with `50 ms` release.
///
/// Computes a sliding window maximum over `[i, i + lookahead]` in `O(N)` using
/// a monotonic deque, smooths attack/release so gain transitions are click-free,
/// and applies the resulting gain envelope in place.
fn apply_lookahead_limiter(samples: &mut [f32], sample_rate: u32, ceiling: f32) {
    if samples.is_empty() || ceiling <= 0.0 {
        return;
    }
    let lookahead = ((sample_rate as usize) / 200).clamp(1, 512); // ~5 ms
    let n = samples.len();

    // Step 1: sliding-window max of `|samples[j]|` for `j in i..min(n, i + lookahead)`.
    let mut window_peak = vec![0.0_f32; n];
    let mut deque: std::collections::VecDeque<(usize, f32)> =
        std::collections::VecDeque::with_capacity(lookahead + 1);
    for (i, peak_slot) in window_peak.iter_mut().enumerate().rev() {
        let mag = samples[i].abs();
        while let Some(&(_, back_mag)) = deque.back() {
            if back_mag <= mag {
                deque.pop_back();
            } else {
                break;
            }
        }
        deque.push_back((i, mag));
        while let Some(&(front_idx, _)) = deque.front() {
            if front_idx >= i + lookahead {
                deque.pop_front();
            } else {
                break;
            }
        }
        *peak_slot = deque.front().map_or(mag, |&(_, m)| m);
    }

    // Step 2: compute target gain `min(1, ceiling / peak)` and smooth release.
    let release = (-1.0 / (0.050 * sample_rate as f32)).exp();
    let mut gain = 1.0_f32;
    for (sample, &peak) in samples.iter_mut().zip(window_peak.iter()) {
        let target_gain = if peak > ceiling { ceiling / peak } else { 1.0 };
        if target_gain < gain {
            // Instant downward clamping against the lookahead peak guarantees
            // sample peaks never exceed `ceiling`.
            gain = target_gain;
        } else {
            gain = release * gain + (1.0 - release) * target_gain;
            if gain > target_gain {
                gain = target_gain;
            }
        }
        *sample *= gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, amp: f32, seconds: f32, sr: u32) -> Vec<f32> {
        let n = (sr as f32 * seconds) as usize;
        (0..n)
            .map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / sr as f32).sin())
            .collect()
    }

    #[test]
    fn silence_returns_none_measurement_and_stays_bit_exact() {
        let silence = vec![0.0_f32; 48_000];
        assert!(measure_loudness(&silence, 48_000).is_none());
        let out = normalize_loudness(&silence, 48_000, LoudnessTarget::Lufs16);
        assert_eq!(out, silence);
    }

    #[test]
    fn normalizes_to_target_lufs_and_respects_true_peak_ceiling() {
        let sr = 48_000;
        let input = tone(440.0, 0.05, 2.0, sr);
        let before = measure_loudness(&input, sr).expect("measurable tone");
        assert!(before.integrated_lufs < -25.0);

        for target in [
            LoudnessTarget::Lufs14,
            LoudnessTarget::Lufs16,
            LoudnessTarget::Lufs23,
        ] {
            let out = normalize_loudness(&input, sr, target);
            assert_eq!(out.len(), input.len());
            assert!(out.iter().all(|s| s.is_finite()));

            let after = measure_loudness(&out, sr).expect("measurable output");
            assert!(
                (after.integrated_lufs - target.lufs()).abs() < 0.5,
                "target {:?}: got {:.2} LUFS",
                target,
                after.integrated_lufs
            );
            assert!(
                after.true_peak_dbtp <= -0.99,
                "target {:?}: true peak {:.2} dBTP exceeded -1.0 dBTP",
                target,
                after.true_peak_dbtp
            );
        }
    }

    #[test]
    fn limiter_caps_hot_transients_at_minus_one_dbtp() {
        let sr = 48_000;
        // Quiet bed with huge hot impulses that would clip hard under naive gain.
        let mut input = tone(300.0, 0.04, 1.5, sr);
        for offset in (sr as usize / 4..input.len()).step_by(sr as usize / 4) {
            for k in 0..32 {
                if offset + k < input.len() {
                    input[offset + k] = 0.95;
                }
            }
        }
        let out = normalize_loudness(&input, sr, LoudnessTarget::Lufs14);
        let after = measure_loudness(&out, sr).expect("measurable output");
        assert!(
            after.true_peak_dbtp <= -0.99,
            "hot transients exceeded true-peak ceiling: {:.2} dBTP",
            after.true_peak_dbtp
        );
    }
}

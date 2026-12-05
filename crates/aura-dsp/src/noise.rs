//! CLN-04/CLN-05: broadband noise removal by STFT magnitude gating.
//!
//! # Algorithm
//!
//! 1. Split the signal into overlapping frames (`~21 ms`, Hann window,
//!    75 % overlap).
//! 2. Estimate a noise magnitude spectrum from the quietest 20 % of frames
//!    (ranked by frame energy). This is the automatic stand-in for the sheet's
//!    `Learn noise` action; an explicit learned profile is a UI/product follow
//!    up, not part of this pure function. The profile is then reduced to a
//!    local minimum across frequency so a held tone, which appears in every
//!    frame including the quiet ones, is not mistaken for noise.
//! 3. For every bin of every frame compute a real gain
//!    `g = clamp(1 - noise / magnitude, floor, 1)` where
//!    `floor = 10^(reduction_db / 20)`. Bins below the estimate fall to the
//!    floor, bins well above it pass untouched.
//! 4. Inverse-transform with the same Hann window and overlap-add, dividing by
//!    the accumulated window power so the level and length are preserved.
//!
//! # Amount
//!
//! `reduction_db` follows CLN-04: `-6 dB` (mild) to `-30 dB` (strong), default
//! `-18 dB`. The value is clamped to that range, and a non-finite value falls
//! back to the default. `None` at the settings level means the pass is off.
//!
//! # Limits
//!
//! This is magnitude gating, not a learned speech model. It removes steady
//! broadband noise (room tone, hiss, fan) and leaves transients and speech
//! mostly intact, but strong gating can produce the usual "musical noise"
//! (isolated warbling bins). The profile is global to the buffer, so a take that
//! changes noise floor halfway through gets one compromise profile. Edges are
//! windowed; the first and last few milliseconds are tapered.

use crate::fft::Fft;
use crate::util::sanitize_sample;
use std::f32::consts::PI;

/// Target frame length in seconds. Ends up rounded to a power of two.
const FRAME_SECONDS: f32 = 0.021;
/// Analysis/synthesis overlap. Four overlapping Hann windows sum to a constant.
const HOP_DIVISOR: usize = 4;
/// Use the quietest `1 / QUIET_DIVISOR` of frames for the noise profile.
const QUIET_DIVISOR: usize = 5;
/// Guard below which a magnitude is treated as silent.
const SILENCE: f32 = 1e-12;

/// Remove steady broadband noise from mono `f32` samples.
///
/// * `input` — mono samples, any length (empty returns empty).
/// * `sample_rate` — frames per second; selects a ~21 ms analysis window.
/// * `reduction_db` — target reduction, clamped to `-30..=-6` dB (CLN-04).
///
/// Length is preserved and the output is always finite. Pure silence stays
/// bit-exact silence.
pub fn noise_removal(input: &[f32], sample_rate: u32, reduction_db: f32) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    if sample_rate == 0 {
        return input.to_vec();
    }

    let reduction_db = if reduction_db.is_finite() {
        reduction_db.clamp(-30.0, -6.0)
    } else {
        crate::DEFAULT_NOISE_REDUCTION_DB
    };
    let floor = 10f32.powf(reduction_db / 20.0);

    let n = frame_len(sample_rate);
    let hop = n / HOP_DIVISOR;
    let half = n / 2;
    let frames = input.len().div_ceil(hop);

    let fft = Fft::new(n);
    let window: Vec<f32> = (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos())
        .collect();

    // Pass 1: frame energy, cheap time-domain sum. No allocation per frame.
    let mut energies = vec![0f64; frames];
    for (frame, energy) in energies.iter_mut().enumerate() {
        let start = frame * hop;
        let end = (start + n).min(input.len());
        let mut sum = 0.0f64;
        for &sample in &input[start..end] {
            let sample = sanitize_sample(sample) as f64;
            sum += sample * sample;
        }
        *energy = sum;
    }

    // The quietest frames approximate the noise floor.
    let mut order: Vec<usize> = (0..frames).collect();
    order.sort_by(|&a, &b| energies[a].total_cmp(&energies[b]));
    let quiet_count = (frames / QUIET_DIVISOR).max(1).min(frames);

    // Pass 2: average magnitude spectrum of those quiet frames.
    let mut noise_mag = vec![0f32; half + 1];
    let mut re = vec![0f32; n];
    let mut im = vec![0f32; n];
    for &frame in &order[..quiet_count] {
        load_frame(input, frame * hop, &window, &mut re, &mut im);
        fft.forward(&mut re, &mut im);
        for (bin, noise) in noise_mag.iter_mut().enumerate() {
            *noise += (re[bin] * re[bin] + im[bin] * im[bin]).sqrt();
        }
    }
    let inv_quiet = 1.0 / quiet_count as f32;
    for noise in noise_mag.iter_mut() {
        *noise *= inv_quiet;
    }

    // A held tone (a note, a whistle) is present in every frame, including the
    // quiet ones, so its narrow peak would leak into the profile and be gated
    // away with the noise. Take a local minimum across frequency so the profile
    // follows the broadband floor instead of the peaks. Broadband noise barely
    // changes over a few bins; a tonal peak stands far above its neighbours.
    const LOCAL_RADIUS: usize = 4;
    let mut noise_floor = vec![0f32; half + 1];
    for (bin, floor) in noise_floor.iter_mut().enumerate() {
        let low = bin.saturating_sub(LOCAL_RADIUS);
        let high = (bin + LOCAL_RADIUS).min(half);
        *floor = noise_mag[low..=high]
            .iter()
            .copied()
            .fold(f32::MAX, f32::min);
    }

    // Pass 3: gate every frame and overlap-add.
    let mut out = vec![0f32; input.len()];
    let mut norm = vec![0f32; input.len()];
    for frame in 0..frames {
        let start = frame * hop;
        load_frame(input, start, &window, &mut re, &mut im);
        fft.forward(&mut re, &mut im);

        for bin in 0..=half {
            let mag = (re[bin] * re[bin] + im[bin] * im[bin]).sqrt();
            let gain = spectral_gain(mag, noise_floor[bin], floor);
            re[bin] *= gain;
            im[bin] *= gain;
            if bin > 0 && bin < half {
                let mirror = n - bin;
                re[mirror] *= gain;
                im[mirror] *= gain;
            }
        }

        fft.inverse(&mut re, &mut im);
        for (i, &w) in window.iter().enumerate() {
            let index = start + i;
            if index >= input.len() {
                break;
            }
            out[index] += re[i] * w;
            norm[index] += w * w;
        }
    }

    for (sample, weight) in out.iter_mut().zip(norm.iter()) {
        if *weight > 1e-9 {
            *sample /= *weight;
        } else {
            *sample = 0.0;
        }
    }

    out
}

fn frame_len(sample_rate: u32) -> usize {
    let target = (sample_rate as f32 * FRAME_SECONDS).round() as usize;
    target.next_power_of_two().clamp(256, 4096)
}

fn load_frame(input: &[f32], start: usize, window: &[f32], re: &mut [f32], im: &mut [f32]) {
    for (i, (r, m)) in re.iter_mut().zip(im.iter_mut()).enumerate() {
        let index = start + i;
        let sample = if index < input.len() {
            sanitize_sample(input[index])
        } else {
            0.0
        };
        *r = sample * window[i];
        *m = 0.0;
    }
}

fn spectral_gain(magnitude: f32, noise: f32, floor: f32) -> f32 {
    if magnitude <= SILENCE || noise <= SILENCE {
        1.0
    } else {
        (1.0 - noise / magnitude).clamp(floor, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{frame_len, spectral_gain};

    #[test]
    fn frame_length_is_a_power_of_two_near_21ms() {
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let n = frame_len(rate);
            assert!(n.is_power_of_two());
            assert!((256..=4096).contains(&n));
        }
    }

    #[test]
    fn gain_respects_floor_and_never_amplifies() {
        assert_eq!(spectral_gain(0.0, 0.0, 0.1), 1.0);
        assert_eq!(spectral_gain(1.0, 0.0, 0.1), 1.0);
        assert!((spectral_gain(1.0, 10.0, 0.1) - 0.1).abs() < f32::EPSILON);
        assert!((spectral_gain(1.0, 0.1, 0.1) - 0.9).abs() < 1e-6);
    }
}

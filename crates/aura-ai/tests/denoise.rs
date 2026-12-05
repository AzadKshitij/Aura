//! Integration tests for the embedded RNNoise denoiser (CLN-04, D-16).
//!
//! Tolerances (documented in the crate module docs):
//!
//! * Speech plus seeded white noise at `-30 dB`: at least **6 dB** of the added
//!   noise is removed (SNR gain) for every seed, and the normalized
//!   cross-correlation with the clean speech stays at least **0.8**.
//! * Room-tone-like seeded pink (1/f) noise at `-30 dB`: RMS drops at least
//!   **6 dB** for every seed.
//! * Clean speech at `-18 dB` and at the strongest `-30 dB`: output RMS within
//!   **6 dB** of the input and normalized cross-correlation at least **0.8**.
//!
//! Uniform white noise is also reported. RNNoise's speech detector sometimes
//! takes a pure uniform floor for speech, so per-seed suppression of *uniform*
//! noise is not a stable property of the model; the average is asserted instead
//! and the per-seed table is printed. Noise reduction is therefore verified on
//! a realistic fixture (pink room tone) and on the model's own domain
//! (speech-plus-noise).
//!
//! Every measurement is printed so a failure reports the real numbers.

use aura_ai::{denoise, is_available, model_info, strength_from_db};

const RATE: u32 = 48_000;

/// Deterministic xorshift noise in `-1..=1`.
fn noise(len: usize, seed: u32) -> Vec<f32> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32) * 2.0 - 1.0
        })
        .collect()
}

/// A voiced, harmonic ~180 Hz stack with a 400 ms on / 150 ms off envelope.
/// Smooth attack/release keep it speech-like.
fn speech_like(len: usize, sample_rate: u32) -> Vec<f32> {
    let fundamental = 180.0_f32;
    let cycle = 0.55_f32; // 400 ms on + 150 ms off
    let mut out = Vec::with_capacity(len);
    for index in 0..len {
        let time = index as f32 / sample_rate as f32;
        let phase = time % cycle;
        let envelope = if phase < 0.01 {
            phase / 0.01
        } else if phase < 0.38 {
            1.0
        } else if phase < 0.4 {
            (0.4 - phase) / 0.02
        } else {
            0.0
        };
        let mut sample = 0.0;
        for harmonic in 1..=8 {
            sample += (std::f32::consts::TAU * fundamental * harmonic as f32 * time).sin()
                / harmonic as f32;
        }
        out.push(envelope * sample);
    }
    scale_to_rms(&mut out, 0.1);
    out
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

fn scale_to_rms(samples: &mut [f32], target: f32) {
    let current = rms(samples);
    if current > 0.0 {
        let gain = target / current;
        for sample in samples.iter_mut() {
            *sample *= gain;
        }
    }
}

/// Decibels of `ratio`, using the amplitude convention.
fn to_db(ratio: f32) -> f32 {
    20.0 * ratio.log10()
}

/// Normalized cross-correlation of two signals.
fn correlation(first: &[f32], second: &[f32]) -> f32 {
    let mut dot = 0.0_f64;
    let mut first_energy = 0.0_f64;
    let mut second_energy = 0.0_f64;
    for (&x, &y) in first.iter().zip(second.iter()) {
        let x = f64::from(x);
        let y = f64::from(y);
        dot += x * y;
        first_energy += x * x;
        second_energy += y * y;
    }
    if first_energy == 0.0 || second_energy == 0.0 {
        return 0.0;
    }
    (dot / (first_energy.sqrt() * second_energy.sqrt())) as f32
}

/// Deterministic pink (1/f) noise via Paul Kellet's IIR filter bank, seeded by
/// the same xorshift white source. This approximates real room tone far better
/// than uniform white noise.
fn pink_noise(len: usize, seed: u32) -> Vec<f32> {
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state as f32 / u32::MAX as f32) * 2.0 - 1.0
    };
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) = (
        0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32,
    );
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let white = next();
        b0 = 0.99886 * b0 + white * 0.055_517_9;
        b1 = 0.99332 * b1 + white * 0.075_075_9;
        b2 = 0.96900 * b2 + white * 0.153_852;
        b3 = 0.86650 * b3 + white * 0.310_485_6;
        b4 = 0.55000 * b4 + white * 0.532_952_2;
        b5 = -0.7616 * b5 - white * 0.016_898;
        let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
        b6 = white * 0.115_926;
        out.push(pink);
    }
    out
}

/// Distinct odd seeds so `seed | 1` does not collapse pairs.
fn seeds(count: u32) -> Vec<u32> {
    (1..=count).map(|i| 2 * i - 1).collect()
}

#[test]
fn model_metadata_is_the_embedded_rnnoise() {
    let info = model_info();
    assert_eq!(info.name, "RNNoise");
    assert_eq!(info.version, "0.5.2");
    assert_eq!(info.size_bytes, 87_521);
    assert_eq!(info.sample_rate, 48_000);
    assert!(is_available(), "the weights are embedded at build time");
}

#[test]
fn length_is_preserved_finite_deterministic_and_edges() {
    let input = noise(9_600, 3); // 200 ms
    let first = denoise(&input, RATE, -18.0);
    let second = denoise(&input, RATE, -18.0);

    assert_eq!(first.len(), input.len(), "length is preserved");
    assert!(
        first.iter().all(|sample| sample.is_finite()),
        "output is finite"
    );
    assert_eq!(first, second, "identical input is bit-identical");

    assert!(denoise(&[], RATE, -18.0).is_empty(), "empty in, empty out");
    assert_eq!(
        denoise(&input, 0, -18.0),
        input,
        "sample_rate 0 returns the input unchanged"
    );

    let silence = vec![0.0_f32; 9_600];
    let out = denoise(&silence, RATE, -18.0);
    assert_eq!(out.len(), silence.len());
    assert!(
        out.iter().all(|&sample| sample == 0.0),
        "pure silence stays bit-exact silence"
    );
}

/// Noise reduction on speech plus noise, the model's own domain. This is the
/// primary noise golden: every seed must clear 6 dB of SNR gain.
#[test]
fn noisy_speech_gains_at_least_6_db_snr_across_seeds() {
    let clean = speech_like(2 * 48_000, RATE);
    let mut gains = Vec::new();
    let mut correlations = Vec::new();
    for seed in seeds(10) {
        let mut noise = noise(clean.len(), seed);
        scale_to_rms(&mut noise, 0.05); // about 6 dB SNR against RMS 0.1 speech
        let input: Vec<f32> = clean.iter().zip(noise.iter()).map(|(c, n)| c + n).collect();

        let output = denoise(&input, RATE, -30.0);
        let error_before = rms(&input
            .iter()
            .zip(clean.iter())
            .map(|(a, c)| a - c)
            .collect::<Vec<_>>());
        let error_after = rms(&output
            .iter()
            .zip(clean.iter())
            .map(|(a, c)| a - c)
            .collect::<Vec<_>>());
        gains.push(to_db(error_before) - to_db(error_after));
        correlations.push(correlation(&clean, &output));
    }

    let minimum_gain = gains.iter().copied().fold(f32::INFINITY, f32::min);
    let minimum_correlation = correlations.iter().copied().fold(f32::INFINITY, f32::min);
    println!("noisy-speech SNR gain per seed (dB): {gains:?}");
    println!(
        "noisy-speech minimum SNR gain {minimum_gain:.2} dB, minimum correlation {minimum_correlation:.3}"
    );

    assert!(
        minimum_gain >= 6.0,
        "expected every seed to gain at least 6 dB SNR; minimum was {minimum_gain:.2} dB \
         (per-seed {gains:?})"
    );
    assert!(
        minimum_correlation >= 0.8,
        "expected speech correlation >= 0.8 for every seed; minimum was {minimum_correlation:.3}"
    );
}

/// Pure-noise suppression is reported, not asserted per seed: the model's
/// speech detector can keep a pure noise floor. The average must still show a
/// clear reduction.
#[test]
fn pure_white_noise_reduces_on_average() {
    let mut drops = Vec::new();
    for seed in seeds(10) {
        let mut input = noise(2 * 48_000, seed);
        scale_to_rms(&mut input, 0.05);
        let output = denoise(&input, RATE, -30.0);
        drops.push(to_db(rms(&input)) - to_db(rms(&output)));
    }
    let mean = drops.iter().sum::<f32>() / drops.len() as f32;
    let minimum = drops.iter().copied().fold(f32::INFINITY, f32::min);
    println!("pure-noise drop per seed (dB): {drops:?}");
    println!("pure-noise mean drop {mean:.2} dB, minimum {minimum:.2} dB");

    assert!(
        mean >= 6.0,
        "expected a mean pure-noise drop of at least 6 dB, measured {mean:.2} dB \
         (per-seed {drops:?}, minimum {minimum:.2} dB)"
    );
}

/// Assert clean speech is kept: RMS within 6 dB and correlation >= 0.8.
fn assert_speech_preserved(amount_db: f32) {
    let input = speech_like(2 * 48_000, RATE);
    let output = denoise(&input, RATE, amount_db);

    let before = rms(&input);
    let after = rms(&output);
    let delta = (to_db(after) - to_db(before)).abs();
    let correlation = correlation(&input, &output);
    println!(
        "clean speech at {amount_db} dB: in RMS {before:.5}, out RMS {after:.5}, \
         delta {delta:.2} dB, correlation {correlation:.3}"
    );

    assert!(
        delta <= 6.0,
        "expected RMS within 6 dB at {amount_db} dB, measured {delta:.2} dB (tolerance 6 dB)"
    );
    assert!(
        correlation >= 0.8,
        "expected correlation >= 0.8 at {amount_db} dB, measured {correlation:.3}"
    );
}

#[test]
fn clean_speech_survives_within_6_db_and_correlation_0_8() {
    assert_speech_preserved(-18.0);
}

#[test]
fn clean_speech_survives_at_strongest_minus_30() {
    assert_speech_preserved(-30.0);
}

/// Noise-only golden over a realistic room-tone fixture: seeded pink (1/f)
/// noise at a quiet level, which is what a real noise floor looks like.
#[test]
fn pink_room_tone_drops_across_seeds() {
    let mut drops = Vec::new();
    for seed in seeds(8) {
        let mut input = pink_noise(2 * 48_000, seed);
        scale_to_rms(&mut input, 0.03);
        let output = denoise(&input, RATE, -30.0);
        drops.push(to_db(rms(&input)) - to_db(rms(&output)));
    }
    let mean = drops.iter().sum::<f32>() / drops.len() as f32;
    let minimum = drops.iter().copied().fold(f32::INFINITY, f32::min);
    println!("pink-room-tone drop per seed (dB): {drops:?}");
    println!("pink-room-tone mean drop {mean:.2} dB, minimum {minimum:.2} dB");

    // Assertion chosen from measured data (see module docs).
    assert!(
        minimum >= 6.0,
        "expected every seed to drop at least 6 dB on pink room tone; minimum was \
         {minimum:.2} dB (per-seed {drops:?})"
    );
}

#[test]
fn strength_mapping_is_monotonic_and_more_strength_reduces_more() {
    let amounts = [-6.0_f32, -12.0, -18.0, -24.0, -30.0];
    let strengths: Vec<f32> = amounts.iter().map(|&db| strength_from_db(db)).collect();

    assert!(strengths[0] > 0.0, "weakest strength is above zero");
    assert!(
        *strengths.last().unwrap() <= 1.0,
        "strongest strength never exceeds one"
    );
    for pair in strengths.windows(2) {
        assert!(
            pair[1] > pair[0],
            "strength must strictly increase: {strengths:?}"
        );
    }

    // A non-finite amount uses the default strength.
    assert!(
        (strength_from_db(f32::NAN) - strength_from_db(-18.0)).abs() < 1e-6,
        "NaN falls back to the default amount"
    );

    // On the same content, a larger amount is strictly more reduction.
    let mut input = noise(2 * 48_000, 12_345);
    scale_to_rms(&mut input, 0.05);
    let levels: Vec<f32> = amounts
        .iter()
        .map(|&db| rms(&denoise(&input, RATE, db)))
        .collect();
    println!("noise RMS by amount {amounts:?}: {levels:?}");
    for pair in levels.windows(2) {
        assert!(
            pair[1] < pair[0],
            "more reduction must lower output RMS: {levels:?}"
        );
    }
}

#[test]
fn other_sample_rates_keep_length_and_are_deterministic() {
    for rate in [44_100_u32, 16_000] {
        let input = noise(rate as usize, 77); // 1 s at the caller's rate
        let first = denoise(&input, rate, -18.0);
        let second = denoise(&input, rate, -18.0);

        assert_eq!(first.len(), input.len(), "length preserved at {rate} Hz");
        assert!(
            first.iter().all(|sample| sample.is_finite()),
            "output finite at {rate} Hz"
        );
        assert_eq!(first, second, "deterministic at {rate} Hz");
    }
}

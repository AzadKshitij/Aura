//! Behavioural tests for the cleanup processors (CLN-04..CLN-06).
//!
//! Signals are generated with a tiny deterministic PRNG, not a dependency, so
//! the tests are reproducible on any machine.

use aura_dsp::{
    CleanupSettings, DeEssSettings, DeHumSettings, HumTarget, LevelerSettings, LoudnessTarget,
    apply_cleanup, de_ess, de_hum, noise_removal, normalize_loudness, voice_leveler,
};

const SR: u32 = 48_000;

/// SplitMix64: small, deterministic, no `rand` dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[-1, 1)`.
    fn next_bipolar(&mut self) -> f32 {
        let unit = (self.next_u64() >> 40) as f32 / (1u64 << 23) as f32;
        unit - 1.0
    }
}

fn sine(amplitude: f32, freq: f32, seconds: f32) -> Vec<f32> {
    let n = (SR as f32 * seconds) as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / SR as f32;
            amplitude * (2.0 * std::f32::consts::PI * freq * t).sin()
        })
        .collect()
}

/// Least-squares amplitude of one sinusoid over the slice.
fn tone_amplitude(samples: &[f32], freq: f32) -> f64 {
    let omega = 2.0 * std::f64::consts::PI * freq as f64 / SR as f64;
    let (mut rc, mut rs, mut cc, mut ss, mut cs) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &sample) in samples.iter().enumerate() {
        let (sin, cos) = (omega * i as f64).sin_cos();
        let sample = sample as f64;
        rc += sample * cos;
        rs += sample * sin;
        cc += cos * cos;
        ss += sin * sin;
        cs += cos * sin;
    }
    let det = cc * ss - cs * cs;
    if det.abs() < 1e-12 {
        return 0.0;
    }
    let a = (rc * ss - rs * cs) / det;
    let b = (rs * cc - rc * cs) / det;
    (a * a + b * b).sqrt()
}

fn tone_power(samples: &[f32], freq: f32) -> f64 {
    let amplitude = tone_amplitude(samples, freq);
    0.5 * amplitude * amplitude
}

fn rms(samples: &[f32]) -> f64 {
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / samples.len() as f64).sqrt()
}

fn snr_db(samples: &[f32], freq: f32) -> f64 {
    let signal = tone_power(samples, freq);
    let total: f64 = samples
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / samples.len() as f64;
    let noise = (total - signal).max(1e-30);
    10.0 * (signal / noise).log10()
}

fn db(ratio: f64) -> f64 {
    20.0 * ratio.log10()
}

#[test]
fn noise_removal_improves_snr_without_hurting_the_tone() {
    let mut rng = Rng::new(0xA11CE);
    let mut input = Vec::with_capacity(SR as usize * 2);
    for i in 0..SR as usize * 2 {
        let t = i as f32 / SR as f32;
        let tone = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        input.push(tone + 0.05 * rng.next_bipolar());
    }

    let output = noise_removal(&input, SR, -18.0);
    assert_eq!(output.len(), input.len());
    assert!(output.iter().all(|s| s.is_finite()));

    // Skip the windowed edges when measuring.
    let region = SR as usize / 4..SR as usize * 7 / 4;
    let before = snr_db(&input[region.clone()], 440.0);
    let after = snr_db(&output[region.clone()], 440.0);
    let gain = after - before;

    let amp_in = tone_amplitude(&input[region.clone()], 440.0);
    let amp_out = tone_amplitude(&output[region], 440.0);
    let amp_error = (amp_out - amp_in).abs() / amp_in;

    println!(
        "noise: SNR {before:.2} -> {after:.2} dB (+{gain:.2}), tone amplitude {amp_in:.4} -> \
         {amp_out:.4} ({:.2} % error)",
        amp_error * 100.0
    );
    assert!(gain > 2.0, "SNR only improved by {gain:.2} dB");
    assert!(
        amp_error < 0.10,
        "tone amplitude moved by {:.1} %",
        amp_error * 100.0
    );
}

#[test]
fn noise_removal_keeps_silence_bit_exact() {
    let input = vec![0.0f32; 8192];
    let output = noise_removal(&input, SR, -24.0);
    assert_eq!(output.len(), input.len());
    assert!(output.iter().all(|&s| s == 0.0));
}

#[test]
fn de_hum_removes_selected_hum_and_keeps_the_tone() {
    let mut input = Vec::with_capacity(SR as usize * 2);
    for i in 0..SR as usize * 2 {
        let t = i as f32 / SR as f32;
        let tau = 2.0 * std::f32::consts::PI;
        input.push(
            0.3 * (tau * 1000.0 * t).sin()
                + 0.5 * (tau * 50.0 * t).sin()
                + 0.3 * (tau * 100.0 * t).sin(),
        );
    }

    let settings = DeHumSettings {
        target: HumTarget::Hz50,
        harmonics: 2,
        amount: 100.0,
    };
    let output = de_hum(&input, SR, settings);
    assert_eq!(output.len(), input.len());
    assert!(output.iter().all(|s| s.is_finite()));

    let region = SR as usize / 10..SR as usize * 19 / 10;
    let hum_in = tone_power(&input[region.clone()], 50.0);
    let hum_out = tone_power(&output[region.clone()], 50.0);
    let second_in = tone_power(&input[region.clone()], 100.0);
    let second_out = tone_power(&output[region.clone()], 100.0);
    let tone_in = tone_amplitude(&input[region.clone()], 1000.0);
    let tone_out = tone_amplitude(&output[region], 1000.0);

    let reduction_50 = db(hum_in / hum_out.max(1e-30));
    let reduction_100 = db(second_in / second_out.max(1e-30));
    let tone_error = (tone_out - tone_in).abs() / tone_in;

    println!(
        "de-hum: 50 Hz -{reduction_50:.1} dB, 100 Hz -{reduction_100:.1} dB, 1 kHz error {:.3} %",
        tone_error * 100.0
    );
    assert!(
        reduction_50 > 40.0,
        "50 Hz only dropped {reduction_50:.1} dB"
    );
    assert!(
        reduction_100 > 40.0,
        "100 Hz only dropped {reduction_100:.1} dB"
    );
    assert!(
        tone_error < 0.01,
        "1 kHz moved by {:.2} %",
        tone_error * 100.0
    );
}

#[test]
fn de_hum_targets_the_chosen_fundamental_only() {
    let input = sine(0.5, 50.0, 2.0);
    let region = SR as usize / 10..SR as usize * 19 / 10;
    let before = tone_power(&input[region.clone()], 50.0);

    let settings_60 = DeHumSettings {
        target: HumTarget::Hz60,
        harmonics: 2,
        amount: 100.0,
    };
    let output_60 = de_hum(&input, SR, settings_60);
    let retained_60 = tone_power(&output_60[region.clone()], 50.0) / before;

    let settings_50 = DeHumSettings {
        target: HumTarget::Hz50,
        harmonics: 2,
        amount: 100.0,
    };
    let output_50 = de_hum(&input, SR, settings_50);
    let retained_50 = tone_power(&output_50[region], 50.0) / before;

    println!(
        "de-hum 60 Hz setting vs 50 Hz hum: retained {retained_60:.4} (50 Hz setting retains \
         {retained_50:.6})"
    );
    // Near-unity retention proves the tone really survives, and the contrast
    // with the 50 Hz setting proves the processor is not simply a no-op.
    assert!(
        (0.99..=1.01).contains(&retained_60),
        "a 60 Hz setting should leave 50 Hz energy near unity, retained {retained_60:.4}"
    );
    assert!(
        retained_50 < retained_60 * 0.01,
        "the 50 Hz setting should remove the hum, retained {retained_50:.6}"
    );
}

#[test]
fn de_hum_auto_detects_the_mains_frequency() {
    let input = sine(0.5, 60.0, 2.0);
    let settings = DeHumSettings {
        target: HumTarget::Auto,
        harmonics: 2,
        amount: 100.0,
    };
    let output = de_hum(&input, SR, settings);
    let region = SR as usize / 10..SR as usize * 19 / 10;
    let before = tone_power(&input[region.clone()], 60.0);
    let after = tone_power(&output[region], 60.0);
    let reduction = db(before / after.max(1e-30));
    println!("de-hum auto: 60 Hz dropped {reduction:.1} dB");
    assert!(reduction > 40.0);
}

#[test]
fn de_hum_keeps_silence_bit_exact() {
    let input = vec![0.0f32; 4096];
    let output = de_hum(&input, SR, DeHumSettings::default());
    assert_eq!(output.len(), input.len());
    assert!(output.iter().all(|&s| s == 0.0));
}

fn burst(freq: f32, amplitude: f32) -> Vec<f32> {
    let n = SR as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / SR as f32;
            if (0.3..0.7).contains(&t) {
                amplitude * (2.0 * std::f32::consts::PI * freq * t).sin()
            } else {
                0.0
            }
        })
        .collect()
}

fn burst_region(samples: &[f32]) -> &[f32] {
    &samples[SR as usize * 35 / 100..SR as usize * 65 / 100]
}

#[test]
fn de_ess_reduces_sibilance_much_more_than_a_low_tone() {
    let sibilance = burst(6000.0, 0.5);
    let low = burst(1000.0, 0.5);
    let settings = DeEssSettings {
        center_hz: 4500.0,
        amount: 40.0,
    };

    let sibilance_out = de_ess(&sibilance, SR, settings);
    let low_out = de_ess(&low, SR, settings);
    assert_eq!(sibilance_out.len(), sibilance.len());
    assert_eq!(low_out.len(), low.len());

    let reduction_6k = db(rms(burst_region(&sibilance)) / rms(burst_region(&sibilance_out)));
    let reduction_1k = db(rms(burst_region(&low)) / rms(burst_region(&low_out)));

    println!("de-ess: 6 kHz -{reduction_6k:.2} dB, 1 kHz -{reduction_1k:.3} dB");
    assert!(
        reduction_6k > 2.0,
        "6 kHz only dropped {reduction_6k:.2} dB"
    );
    assert!(
        reduction_1k < 0.2,
        "1 kHz should be almost untouched, dropped {reduction_1k:.3} dB"
    );
}

#[test]
fn de_ess_amount_zero_is_a_noop_and_hundred_is_stronger() {
    let input = burst(6000.0, 0.5);

    let zero = de_ess(
        &input,
        SR,
        DeEssSettings {
            center_hz: 4500.0,
            amount: 0.0,
        },
    );
    assert_eq!(zero, input);

    let moderate = de_ess(
        &input,
        SR,
        DeEssSettings {
            center_hz: 4500.0,
            amount: 40.0,
        },
    );
    let strong = de_ess(
        &input,
        SR,
        DeEssSettings {
            center_hz: 4500.0,
            amount: 100.0,
        },
    );

    let moderate_rms = rms(burst_region(&moderate));
    let strong_rms = rms(burst_region(&strong));
    println!("de-ess amount: 40 -> RMS {moderate_rms:.5}, 100 -> RMS {strong_rms:.5}");
    assert!(strong_rms < moderate_rms * 0.9);
    assert!(strong.iter().all(|s| s.is_finite()));
}

#[test]
fn processors_are_deterministic() {
    let mut rng = Rng::new(0x5EED);
    let input: Vec<f32> = (0..SR as usize)
        .map(|i| {
            let t = i as f32 / SR as f32;
            let tau = 2.0 * std::f32::consts::PI;
            0.3 * (tau * 220.0 * t).sin() + 0.4 * (tau * 50.0 * t).sin() + 0.2 * rng.next_bipolar()
        })
        .collect();

    let settings = CleanupSettings {
        noise_removal: Some(-18.0),
        de_hum: Some(DeHumSettings::default()),
        de_ess: Some(DeEssSettings::default()),
        leveler: Some(LevelerSettings::default()),
        loudness: Some(LoudnessTarget::Lufs16),
        ..CleanupSettings::default()
    };

    let first = apply_cleanup(&input, SR, &settings);
    let second = apply_cleanup(&input, SR, &settings);
    assert_eq!(first.len(), input.len());
    for (a, b) in first.iter().zip(second.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }
}

#[test]
fn extreme_finite_input_produces_finite_output() {
    let mut rng = Rng::new(0xBAD);
    let input: Vec<f32> = (0..8192).map(|_| 10.0 * rng.next_bipolar()).collect();

    let settings = CleanupSettings {
        noise_removal: Some(-30.0),
        de_hum: Some(DeHumSettings {
            target: HumTarget::Auto,
            harmonics: 4,
            amount: 100.0,
        }),
        de_ess: Some(DeEssSettings {
            center_hz: 9000.0,
            amount: 100.0,
        }),
        leveler: Some(LevelerSettings { amount: 100.0 }),
        loudness: Some(LoudnessTarget::Lufs14),
        ..CleanupSettings::default()
    };

    let output = apply_cleanup(&input, SR, &settings);
    assert_eq!(output.len(), input.len());
    for sample in &output {
        assert!(sample.is_finite(), "non-finite output {sample}");
    }

    // Individual passes too, including a hard two-level input.
    let alternating: Vec<f32> = (0..4096)
        .map(|i| if i % 2 == 0 { 10.0 } else { -10.0 })
        .collect();
    assert!(
        noise_removal(&alternating, SR, -30.0)
            .iter()
            .all(|s| s.is_finite())
    );
    assert!(
        de_hum(&alternating, SR, DeHumSettings::default())
            .iter()
            .all(|s| s.is_finite())
    );
    assert!(
        de_ess(&alternating, SR, DeEssSettings::default())
            .iter()
            .all(|s| s.is_finite())
    );
    assert!(
        voice_leveler(&alternating, SR, LevelerSettings::default())
            .iter()
            .all(|s| s.is_finite())
    );
    assert!(
        normalize_loudness(&alternating, SR, LoudnessTarget::Lufs16)
            .iter()
            .all(|s| s.is_finite())
    );
}

#[test]
fn empty_input_is_handled_everywhere() {
    assert!(noise_removal(&[], SR, -18.0).is_empty());
    assert!(de_hum(&[], SR, DeHumSettings::default()).is_empty());
    assert!(de_ess(&[], SR, DeEssSettings::default()).is_empty());
    assert!(voice_leveler(&[], SR, LevelerSettings::default()).is_empty());
    assert!(normalize_loudness(&[], SR, LoudnessTarget::Lufs16).is_empty());
    assert!(apply_cleanup(&[], SR, &CleanupSettings::default()).is_empty());
}

#[test]
fn nan_parameters_do_not_panic_and_stay_finite() {
    let input = sine(0.3, 440.0, 0.5);
    let outputs = [
        noise_removal(&input, SR, f32::NAN),
        de_hum(
            &input,
            SR,
            DeHumSettings {
                amount: f32::NAN,
                ..DeHumSettings::default()
            },
        ),
        de_ess(
            &input,
            SR,
            DeEssSettings {
                center_hz: f32::NAN,
                amount: f32::NAN,
            },
        ),
        voice_leveler(&input, SR, LevelerSettings { amount: f32::NAN }),
        apply_cleanup(
            &input,
            SR,
            &CleanupSettings {
                noise_removal: Some(f32::NAN),
                de_hum: Some(DeHumSettings {
                    amount: f32::NAN,
                    ..DeHumSettings::default()
                }),
                de_ess: Some(DeEssSettings {
                    center_hz: f32::NAN,
                    amount: f32::NAN,
                }),
                leveler: Some(LevelerSettings { amount: f32::NAN }),
                loudness: Some(LoudnessTarget::Lufs16),
                ..CleanupSettings::default()
            },
        ),
    ];

    for output in outputs {
        assert_eq!(output.len(), input.len());
        assert!(
            output.iter().all(|sample| sample.is_finite()),
            "NaN settings leaked a non-finite sample"
        );
    }
}

#[test]
fn f32_max_and_non_finite_input_stay_finite() {
    let mut input = vec![f32::MAX, f32::MIN, f32::NAN, f32::INFINITY];
    input.extend((0..4096).map(|i| if i % 2 == 0 { f32::MAX } else { f32::MIN }));

    let outputs = [
        noise_removal(&input, SR, -18.0),
        de_hum(&input, SR, DeHumSettings::default()),
        de_ess(&input, SR, DeEssSettings::default()),
        voice_leveler(&input, SR, LevelerSettings::default()),
        normalize_loudness(&input, SR, LoudnessTarget::Lufs16),
        apply_cleanup(
            &input,
            SR,
            &CleanupSettings {
                noise_removal: Some(-24.0),
                de_hum: Some(DeHumSettings::default()),
                de_ess: Some(DeEssSettings::default()),
                leveler: Some(LevelerSettings::default()),
                loudness: Some(LoudnessTarget::Lufs16),
                ..CleanupSettings::default()
            },
        ),
    ];

    for output in outputs {
        assert_eq!(output.len(), input.len());
        assert!(
            output.iter().all(|sample| sample.is_finite()),
            "extreme input produced a non-finite sample"
        );
    }
}

#[test]
fn settings_are_clamped_not_rejected() {
    // Out-of-range values still produce a finite, length-preserving buffer.
    let input = sine(0.2, 440.0, 1.0);
    let output = noise_removal(&input, SR, 12.0); // clamps to -6 dB
    assert_eq!(output.len(), input.len());
    assert!(output.iter().all(|s| s.is_finite()));

    let out = de_ess(
        &input,
        SR,
        DeEssSettings {
            center_hz: 1.0,
            amount: 250.0,
        },
    );
    assert_eq!(out.len(), input.len());
    assert!(out.iter().all(|s| s.is_finite()));
}

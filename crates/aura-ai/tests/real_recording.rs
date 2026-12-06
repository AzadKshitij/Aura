//! A real noisy recording through the production denoise registry.
//!
//! Gated on explicit files so a plain `cargo test --workspace` never reads a
//! machine-specific path:
//!
//! - `AURA_REAL_RECORDING` — the noisy WAV to clean.
//! - `AURA_REAL_CLEAN` — the matching clean recording, used to measure the true
//!   SNR improvement.
//! - `AURA_DEEP_FILTER_EXE` — optional; when set, the DeepFilterNet CLI backend
//!   is measured next to the embedded model.
//!
//! The test writes every cleaned take to the system temp directory, so a failure
//! can be listened to, and prints RMS, noise-floor and SNR numbers for each
//! backend.

use std::path::{Path, PathBuf};

use aura_ai::config::BackendSelection;
use aura_ai::registry_from;
use aura_io::{Wav, WavFormat, read_wav, write_wav};

const RATE: u32 = 48_000;
const WINDOW: usize = 24_000; // 0.5 s
const HOP: usize = 2_400; // 50 ms

/// One backend's result on the recording.
struct Measured {
    label: String,
    samples: Vec<f32>,
}

fn read(path: &Path) -> Wav {
    read_wav(path).unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

fn rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples
        .iter()
        .map(|sample| f64::from(*sample) * f64::from(*sample))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}

fn dbfs(value: f64) -> f64 {
    if value <= 1e-12 {
        -240.0
    } else {
        20.0 * value.log10()
    }
}

fn snr_db(clean: &[f32], estimate: &[f32]) -> f64 {
    let clean_energy: f64 = clean
        .iter()
        .map(|sample| f64::from(*sample) * f64::from(*sample))
        .sum();
    let error_energy: f64 = clean
        .iter()
        .zip(estimate)
        .map(|(clean, estimate)| {
            let error = f64::from(*clean) - f64::from(*estimate);
            error * error
        })
        .sum();
    10.0 * (clean_energy / error_energy.max(1e-20)).log10()
}

/// Pearson correlation over frames where the clean reference is above `gate`.
fn speech_correlation(clean: &[f32], estimate: &[f32], gate: f64) -> f64 {
    let mut c = Vec::new();
    let mut e = Vec::new();
    for (clean_chunk, estimate_chunk) in clean.chunks(480).zip(estimate.chunks(480)) {
        if rms(clean_chunk) < gate {
            continue;
        }
        c.extend_from_slice(clean_chunk);
        e.extend_from_slice(estimate_chunk);
    }
    if c.len() < 2 {
        return 0.0;
    }
    let mean_c = c.iter().map(|x| f64::from(*x)).sum::<f64>() / c.len() as f64;
    let mean_e = e.iter().map(|x| f64::from(*x)).sum::<f64>() / e.len() as f64;
    let mut num = 0.0;
    let mut dc = 0.0;
    let mut de = 0.0;
    for (c, e) in c.iter().zip(&e) {
        let c = f64::from(*c) - mean_c;
        let e = f64::from(*e) - mean_e;
        num += c * e;
        dc += c * c;
        de += e * e;
    }
    num / (dc * de).sqrt().max(1e-20)
}

/// The start of the quietest half-second, where the background noise is alone.
fn quietest_window(samples: &[f32]) -> usize {
    if samples.len() <= WINDOW {
        return 0;
    }
    let mut best = (f64::INFINITY, 0);
    for start in (0..=samples.len() - WINDOW).step_by(HOP) {
        let level = rms(&samples[start..start + WINDOW]);
        if level < best.0 {
            best = (level, start);
        }
    }
    best.1
}

fn run_backend(selection: BackendSelection, input: &[f32], reduction_db: f32) -> Option<Measured> {
    if !aura_ai::backend_ready(selection) {
        eprintln!("SKIP: {} is not installed", selection.display_name());
        return None;
    }
    let registry = registry_from(selection);
    let run = registry.run(input, RATE, reduction_db);
    if !run.failures.is_empty() {
        eprintln!("{} failed: {:?}", selection.display_name(), run.failures);
        return None;
    }
    let label = if selection == BackendSelection::Embedded {
        "RNNoise".to_owned()
    } else {
        selection.display_name().to_owned()
    };
    Some(Measured {
        label: format!("{label} @ {reduction_db:.0} dB"),
        samples: run.samples,
    })
}

fn output_path(label: &str) -> PathBuf {
    let safe: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    std::env::temp_dir().join(format!("aura-real-{safe}.wav"))
}

#[test]
fn a_real_noisy_recording_is_cleaned() {
    let (Some(noisy_path), Some(clean_path)) = (
        std::env::var_os("AURA_REAL_RECORDING"),
        std::env::var_os("AURA_REAL_CLEAN"),
    ) else {
        eprintln!(
            "SKIP: set AURA_REAL_RECORDING and AURA_REAL_CLEAN to a noisy take and its clean reference"
        );
        return;
    };
    let noisy = read(Path::new(&noisy_path));
    let clean = read(Path::new(&clean_path));
    assert_eq!(
        noisy.sample_rate, RATE,
        "the fixture must be 48 kHz for a direct comparison"
    );
    assert_eq!(
        noisy.samples.len(),
        clean.samples.len(),
        "the reference must have the same length as the recording"
    );

    let input_snr = snr_db(&clean.samples, &noisy.samples);
    assert!(
        input_snr < 3.0,
        "the fixture should be genuinely noisy, got {input_snr:.2} dB SNR"
    );
    let quiet = quietest_window(&noisy.samples);
    let quiet_input = rms(&noisy.samples[quiet..quiet + WINDOW]);
    let quiet_clean = rms(&clean.samples[quiet..quiet + WINDOW]);

    println!(
        "input: {} samples, RMS {:.1} dBFS, quiet window at {:.2} s: {:.1} dBFS (clean {:.1} dBFS), SNR {:.1} dB",
        noisy.samples.len(),
        dbfs(rms(&noisy.samples)),
        quiet as f64 / RATE as f64,
        dbfs(quiet_input),
        dbfs(quiet_clean),
        input_snr
    );

    let mut results = vec![
        run_backend(BackendSelection::Embedded, &noisy.samples, -18.0),
        run_backend(BackendSelection::Embedded, &noisy.samples, -30.0),
        run_backend(BackendSelection::DeepFilterExe, &noisy.samples, -18.0),
        run_backend(BackendSelection::DeepFilterExe, &noisy.samples, -30.0),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    assert!(!results.is_empty(), "no backend produced audio");

    for measured in &mut results {
        let path = output_path(&measured.label);
        write_wav(
            &path,
            &Wav {
                sample_rate: RATE,
                channels: 1,
                samples: measured.samples.clone(),
            },
            WavFormat::Pcm16,
        )
        .unwrap_or_else(|error| panic!("cannot write {}: {error}", path.display()));
        let snr = snr_db(&clean.samples, &measured.samples);
        let quiet_level = rms(&measured.samples[quiet..quiet + WINDOW]);
        let correlation = speech_correlation(&clean.samples, &measured.samples, 0.01);
        println!(
            "{:<28} SNR {:>6.1} dB ({:+.1}), quiet {:>6.1} dBFS, speech r {:>4.2}, wrote {}",
            measured.label,
            snr,
            snr - input_snr,
            dbfs(quiet_level),
            correlation,
            path.display()
        );
        assert!(
            snr > input_snr + 1.0,
            "{} must improve the SNR, got {snr:.1} vs {input_snr:.1} dB",
            measured.label
        );
        assert!(
            correlation > 0.5,
            "{} must keep the speech, correlation {correlation:.2}",
            measured.label
        );
        assert!(
            quiet_level < quiet_input,
            "{} must lower the noise floor: {:.1} vs {:.1} dBFS",
            measured.label,
            dbfs(quiet_level),
            dbfs(quiet_input)
        );
    }
}

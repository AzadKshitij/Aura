//! Tests for the DeepFilterNet CLI adapter (D-19, D-20).
//!
//! The first test needs no tool at all: a missing executable is reported as
//! [`DenoiseError::Unavailable`]. The rest are smoke tests against the real
//! `deep-filter.exe`, which only run when `AURA_DEEP_FILTER_EXE` points at it:
//! unset means `SKIP:` and return, so a plain `cargo test --workspace` stays
//! portable and a checkout without the tool still passes. `RAN:` marks the runs
//! that did the work.

use std::path::PathBuf;
use std::time::Duration;

use aura_ai::DenoiseBackend;
use aura_ai::external::{DenoiseTool, ExternalBackend};
use aura_ai::external_exe::DeepFilterExeTool;
use aura_ai::{DenoiseError, ModelInfo};

const RATE: u32 = 48_000;

/// The executable to smoke-test: `AURA_DEEP_FILTER_EXE` when it points at a
/// file. There is no machine-specific default: tests never assume a tool is
/// installed, development passes the override explicitly.
fn exe_path() -> Option<PathBuf> {
    match std::env::var_os("AURA_DEEP_FILTER_EXE") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            path.is_file().then_some(path)
        }
        _ => None,
    }
}

/// Deterministic xorshift noise in `-1..=1`, the same source the other aura-ai
/// tests use.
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

/// Noise at a given RMS, so two runs can be compared in decibels.
fn noise_at_rms(len: usize, seed: u32, rms: f32) -> Vec<f32> {
    let raw = noise(len, seed);
    let gain = rms / rms_of(&raw).max(f32::MIN_POSITIVE);
    raw.iter().map(|sample| sample * gain).collect()
}

/// Root-mean-square level of `samples`.
fn rms_of(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mean_square: f64 = samples
        .iter()
        .map(|&sample| f64::from(sample) * f64::from(sample))
        .sum::<f64>()
        / samples.len() as f64;
    mean_square.sqrt() as f32
}

/// The drop from `before` to `after` in dB (positive means quieter).
fn drop_db(before: f32, after: f32) -> f32 {
    20.0 * (before / after.max(f32::MIN_POSITIVE)).log10()
}

#[test]
fn missing_binary_is_unavailable() {
    let backend = ExternalBackend::new(DeepFilterExeTool::new(r"C:\no-such\deep-filter.exe"));
    let input = [0.1_f32, -0.1, 0.2, -0.2, 0.05];
    let error = match backend.denoise(&input, RATE, -18.0) {
        Ok(samples) => panic!(
            "a missing tool cannot denoise (got {} samples)",
            samples.len()
        ),
        Err(error) => error,
    };
    assert!(
        matches!(error, DenoiseError::Unavailable(_)),
        "expected Unavailable, got {error:?}"
    );
    assert!(
        !backend.available(),
        "a missing executable is not available"
    );
}

#[test]
fn real_deep_filter_denoises_noise() {
    let Some(exe) = exe_path() else {
        eprintln!("SKIP: set AURA_DEEP_FILTER_EXE to run the real deep-filter smoke");
        return;
    };

    let tool = DeepFilterExeTool::new(&exe).with_timeout(Duration::from_secs(120));
    let info: ModelInfo = tool.info();
    assert_eq!(info.sample_rate, RATE);
    assert_eq!(info.name, "DeepFilterNet3 (CLI)");
    assert!(info.size_bytes > 0, "the executable has a size");

    let input = noise_at_rms(RATE as usize, 0x5EED, 0.05);
    let backend = ExternalBackend::new(tool);
    let output = match backend.denoise(&input, RATE, -30.0) {
        Ok(samples) => samples,
        Err(error) => panic!("deep-filter.exe failed: {error}"),
    };

    assert_eq!(output.len(), input.len(), "the take keeps its length");
    assert!(
        output.iter().all(|sample| sample.is_finite()),
        "the output is finite"
    );
    assert_ne!(output, input, "the tool actually processed the take");

    let input_rms = rms_of(&input);
    let output_rms = rms_of(&output);
    let dropped = drop_db(input_rms, output_rms);
    eprintln!(
        "RAN: {} reported {input_rms:.4} RMS and {output_rms:.4} RMS, a {dropped:.1} dB drop",
        exe.display()
    );
    assert!(
        dropped >= 0.5,
        "noise should lose at least 0.5 dB (got {dropped:.2} dB)"
    );
}

#[test]
fn real_deep_filter_preserves_length_at_44k() {
    let Some(exe) = exe_path() else {
        eprintln!("SKIP: set AURA_DEEP_FILTER_EXE to run the real deep-filter smoke");
        return;
    };

    let tool = DeepFilterExeTool::new(&exe).with_timeout(Duration::from_secs(120));
    let input = noise_at_rms(RATE as usize / 2, 0xA17E, 0.05);
    let backend = ExternalBackend::new(tool);
    // The adapter resamples for the tool and back; the caller's length wins.
    let output = match backend.denoise(&input, 44_100, -18.0) {
        Ok(samples) => samples,
        Err(error) => panic!("deep-filter.exe failed at 44.1 kHz: {error}"),
    };

    assert_eq!(output.len(), input.len(), "the take keeps its length");
    assert!(
        output.iter().all(|sample| sample.is_finite()),
        "the output is finite"
    );
    eprintln!(
        "RAN: {} at 44.1 kHz preserved {} samples, {:.4} -> {:.4} RMS",
        exe.display(),
        output.len(),
        rms_of(&input),
        rms_of(&output)
    );
}

#[cfg(windows)]
#[test]
fn nonzero_exit_is_reported() {
    // `where.exe` with options it does not know exits 2 and prints a message;
    // it stands in for a misconfigured or broken tool.
    let exe = PathBuf::from(r"C:\Windows\System32\where.exe");
    if !exe.is_file() {
        eprintln!("SKIP: where.exe not found at {}", exe.display());
        return;
    }

    let tool = DeepFilterExeTool::new(&exe).with_timeout(Duration::from_secs(10));
    let input = noise_at_rms(RATE as usize / 10, 0xBAD, 0.05);
    let error = match tool.run(&input) {
        Ok(samples) => panic!("where.exe cannot denoise (got {} samples)", samples.len()),
        Err(error) => error,
    };

    match error {
        DenoiseError::Process { code, stderr } => {
            let code = code.expect("a failure exit has a code");
            assert_ne!(code, 0, "a nonzero exit is a failure");
            eprintln!(
                "RAN: {} exited {code} and was reported as Process ({stderr})",
                exe.display()
            );
        }
        other => panic!("expected Process, got {other:?}"),
    }
}

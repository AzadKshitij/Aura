//! Real-plugin smoke tests for the LADSPA helper (D-19, D-20).
//!
//! The real run is gated on an explicit `AURA_DEEP_FILTER_LADSPA_DLL` that points
//! at the plugin: with it the helper runs the plugin end to end, and without it
//! the test prints `SKIP:` and returns, so a plain `cargo test --workspace` is
//! portable. A separate test proves a missing DLL fails cleanly with a nonzero
//! exit and no panic, and needs no tool at all.

use std::path::{Path, PathBuf};
use std::process::Command;

use aura_io::{Wav, WavFormat, read_wav, write_wav};

const RATE: u32 = 48_000;

/// The plugin to test: `AURA_DEEP_FILTER_LADSPA_DLL` when it points at a file.
/// There is no machine-specific default; the smoke test is skipped without it.
fn dll_path() -> Option<PathBuf> {
    match std::env::var_os("AURA_DEEP_FILTER_LADSPA_DLL") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            path.is_file().then_some(path)
        }
        _ => None,
    }
}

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

/// A per-test scratch path in the system temp directory.
fn scratch(label: &str, extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "aura-ladspa-host-{}-{label}.{extension}",
        std::process::id()
    ))
}

/// Write `samples` as a 48 kHz mono F32 WAV at `path`.
fn write_fixture(path: &Path, samples: &[f32]) {
    let wav = Wav {
        sample_rate: RATE,
        channels: 1,
        samples: samples.to_vec(),
    };
    write_wav(path, &wav, WavFormat::F32).expect("write the test fixture");
}

#[test]
fn the_helper_denoises_with_the_real_plugin() {
    let Some(dll) = dll_path() else {
        eprintln!(
            "SKIP: set AURA_DEEP_FILTER_LADSPA_DLL to a deep_filter_ladspa DLL to run the real plugin smoke"
        );
        return;
    };

    let input_path = scratch("in", "wav");
    let output_path = scratch("out", "wav");
    let input = noise(RATE as usize, 11);
    write_fixture(&input_path, &input);

    let result = Command::new(env!("CARGO_BIN_EXE_aura-ladspa-host"))
        .arg(&dll)
        .arg(&input_path)
        .arg(&output_path)
        .output()
        .expect("run the helper");

    let _ = std::fs::remove_file(&input_path);

    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.success(),
        "helper failed ({:?}): {}",
        result.status.code(),
        stderr.trim()
    );

    let output = read_wav(&output_path).expect("read the helper's output");
    let _ = std::fs::remove_file(&output_path);

    assert_eq!(output.sample_rate, RATE, "output stays 48 kHz");
    assert_eq!(output.channels, 1, "output stays mono");
    assert_eq!(
        output.samples.len(),
        input.len(),
        "the helper preserves the sample count"
    );
    assert!(
        output.samples.iter().all(|sample| sample.is_finite()),
        "every output sample is finite"
    );
    assert!(
        output
            .samples
            .iter()
            .zip(&input)
            .any(|(&wet, &dry)| (wet - dry).abs() > 1e-6),
        "the plugin changed the audio"
    );

    eprintln!("RAN: helper denoised 1 s through {}", dll.display());
}

#[test]
fn a_missing_dll_fails_cleanly() {
    let input_path = scratch("missing-in", "wav");
    let output_path = scratch("missing-out", "wav");
    let missing = scratch("no-such-plugin", "dll");
    let _ = std::fs::remove_file(&missing);

    write_fixture(&input_path, &noise(4_800, 5));

    let result = Command::new(env!("CARGO_BIN_EXE_aura-ladspa-host"))
        .arg(&missing)
        .arg(&input_path)
        .arg(&output_path)
        .output()
        .expect("run the helper");

    let _ = std::fs::remove_file(&input_path);
    let _ = std::fs::remove_file(&output_path);

    assert!(
        !result.status.success(),
        "a missing plugin is a failure, got {:?}",
        result.status.code()
    );
    assert!(
        !result.stderr.is_empty(),
        "the failure is explained on stderr"
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        !stderr.contains("panicked"),
        "the helper must not panic: {}",
        stderr.trim()
    );
}

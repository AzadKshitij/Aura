//! Real-plugin smoke test for the LADSPA adapter (D-19, D-20).
//!
//! The real run is gated on explicit overrides: both `AURA_DEEP_FILTER_LADSPA_DLL`
//! and `AURA_LADSPA_HOST_EXE` must be set and point at files. With them the test
//! denoises 0.5 s of noise through the full path (`ExternalBackend` -> helper
//! child process -> LADSPA plugin) and checks the output; without them it prints
//! one `SKIP:` line naming what is missing and returns, so a plain
//! `cargo test --workspace` is portable. A second test proves a missing DLL is
//! reported as [`DenoiseError::Unavailable`] and needs no tool at all.

use std::path::PathBuf;

use aura_ai::DenoiseBackend;
use aura_ai::DenoiseError;
use aura_ai::external::DenoiseTool;
use aura_ai::external::ExternalBackend;
use aura_ai::external_ladspa::DeepFilterLadspaTool;

const RATE: u32 = 48_000;

/// The plugin and helper to smoke-test, both from explicit `AURA_*` overrides.
///
/// There is no machine-specific default: a test never assumes a tool is
/// installed. Returns the names of the settings that are missing or do not point
/// at a file.
fn tool_paths() -> Result<(PathBuf, PathBuf), String> {
    let mut missing = Vec::new();
    let mut resolve = |env: &str| match std::env::var_os(env) {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if path.is_file() {
                Some(path)
            } else {
                missing.push(format!("{env} (not a file)"));
                None
            }
        }
        _ => {
            missing.push(env.to_string());
            None
        }
    };

    let dll = resolve("AURA_DEEP_FILTER_LADSPA_DLL");
    let helper = resolve("AURA_LADSPA_HOST_EXE");
    match (dll, helper) {
        (Some(dll), Some(helper)) => Ok((dll, helper)),
        _ => Err(missing.join(", ")),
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

#[test]
fn the_adapter_denoises_through_the_helper() {
    let (dll, helper) = match tool_paths() {
        Ok(paths) => paths,
        Err(missing) => {
            eprintln!(
                "SKIP: set AURA_DEEP_FILTER_LADSPA_DLL and AURA_LADSPA_HOST_EXE to run the real LADSPA smoke (missing: {missing})"
            );
            return;
        }
    };

    let backend = ExternalBackend::new(DeepFilterLadspaTool::new(dll.clone(), helper.clone()));
    let input = noise(RATE as usize / 2, 7); // 0.5 s

    let output = backend
        .denoise(&input, RATE, -18.0)
        .expect("denoise through the helper");

    assert_eq!(output.len(), input.len(), "the adapter preserves length");
    assert!(
        output.iter().all(|sample| sample.is_finite()),
        "every output sample is finite"
    );
    assert!(
        output
            .iter()
            .zip(&input)
            .any(|(&wet, &dry)| (wet - dry).abs() > 1e-6),
        "the plugin changed the audio"
    );

    eprintln!(
        "RAN: adapter denoised 0.5 s through {} via {}",
        dll.display(),
        helper.display()
    );
}

#[test]
fn a_missing_dll_is_unavailable() {
    let missing = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("no-such-plugin.dll");
    let helper = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("no-such-helper.exe");
    let tool = DeepFilterLadspaTool::new(missing, helper);

    match tool.available() {
        Err(DenoiseError::Unavailable(message)) => {
            assert!(
                message.contains("LADSPA"),
                "the message names the missing plugin: {message}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

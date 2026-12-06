//! Tests for the configured backend seam (D-19, D-20).
//!
//! These prove that [`registry_from`] and [`registry_with_backend`] install the
//! backend the configuration names, keep the embedded RNNoise model as the
//! fallback, and leave an external backend out of the registry when its tool is
//! missing. Every backend here is a deterministic mock, so no environment
//! variable, file or child process is involved: the selection is passed in, not
//! read from the environment.

use aura_ai::config::BackendSelection;
use aura_ai::{
    DenoiseBackend, DenoiseError, ModelInfo, RnNoiseBackend, registry_from, registry_with_backend,
};

const RATE: u32 = 48_000;

/// Deterministic xorshift noise in `-1..=1`, the same source the golden tests use.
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

/// Metadata for a test backend with the given name.
fn info(name: &'static str) -> ModelInfo {
    ModelInfo {
        name,
        version: "test",
        size_bytes: 0,
        sample_rate: RATE,
    }
}

/// An installed mock backend that halves every sample, so its output is
/// unmistakable against the embedded model's.
struct Halving;

impl DenoiseBackend for Halving {
    fn info(&self) -> ModelInfo {
        info("Mock")
    }

    fn denoise(
        &self,
        input: &[f32],
        _sample_rate: u32,
        _reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        Ok(input.iter().map(|sample| sample * 0.5).collect())
    }
}

/// A mock backend whose tool files are not installed.
struct Missing;

impl DenoiseBackend for Missing {
    fn info(&self) -> ModelInfo {
        info("Missing")
    }

    fn available(&self) -> bool {
        false
    }

    fn denoise(
        &self,
        _input: &[f32],
        _sample_rate: u32,
        _reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        Err(DenoiseError::Unavailable(
            "`deep-filter.exe` was not found".into(),
        ))
    }
}

/// A mock backend that is installed but fails when it runs.
struct Broken;

impl DenoiseBackend for Broken {
    fn info(&self) -> ModelInfo {
        info("Mock")
    }

    fn denoise(
        &self,
        _input: &[f32],
        _sample_rate: u32,
        _reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        Err(DenoiseError::Process {
            code: Some(7),
            stderr: "boom".into(),
        })
    }
}

#[test]
fn embedded_registry_is_the_default_and_processes() {
    let registry = registry_from(BackendSelection::Embedded);
    assert_eq!(
        registry.models().len(),
        1,
        "the embedded selection installs the embedded model alone"
    );
    assert_eq!(
        registry.info().name,
        "RNNoise",
        "the embedded model is the default"
    );

    let input = noise(9_600, 3); // 200 ms
    let out = registry.denoise(&input, RATE, -18.0);
    assert_eq!(out.len(), input.len(), "length is preserved");
    assert!(
        out.iter().all(|sample| sample.is_finite()),
        "output is finite"
    );
    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(run.backend, "RNNoise", "the embedded model ran");
    assert!(run.failures.is_empty(), "nothing failed");
}

#[test]
fn an_available_external_backend_is_default_and_used() {
    let registry = registry_with_backend(Halving);
    assert_eq!(
        registry.models().len(),
        2,
        "the external backend and the embedded fallback are both registered"
    );
    assert_eq!(
        registry.info().name,
        "Mock",
        "an available external backend is the default"
    );

    let input = noise(4_800, 11);
    let expected: Vec<f32> = input.iter().map(|sample| sample * 0.5).collect();

    assert_eq!(
        registry.denoise(&input, RATE, -18.0),
        expected,
        "the mock backend's output comes back through the plain denoise call"
    );

    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(run.backend, "Mock", "the run names the backend that ran");
    assert_eq!(run.samples, expected);
    assert!(
        run.failures.is_empty(),
        "the external backend succeeded, so the fallback never ran"
    );
}

#[test]
fn an_unavailable_external_backend_is_not_registered() {
    let registry = registry_with_backend(Missing);
    assert_eq!(
        registry.models().len(),
        1,
        "a missing tool is left out instead of being listed"
    );
    assert_eq!(
        registry.info().name,
        "RNNoise",
        "the embedded model stays the default, so the chip is honest"
    );

    let input = noise(4_800, 5);
    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(run.backend, "RNNoise");
    assert!(run.failures.is_empty(), "the missing tool was never tried");
}

#[test]
fn a_failing_external_default_falls_back_to_embedded() {
    let registry = registry_with_backend(Broken);
    assert_eq!(
        registry.info().name,
        "Mock",
        "the failing backend is still the default"
    );

    let input = noise(9_600, 13);
    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(
        run.backend, "RNNoise",
        "the embedded model is tried after the default fails"
    );
    assert_eq!(run.failures.len(), 1, "the external failure is recorded");
    assert_eq!(run.failures[0].0, "Mock");
    assert_eq!(
        run.failures[0].1,
        DenoiseError::Process {
            code: Some(7),
            stderr: "boom".into()
        },
        "the failure keeps the tool's exit code and message"
    );

    let embedded = RnNoiseBackend
        .denoise(&input, RATE, -18.0)
        .expect("the embedded model always succeeds");
    assert_eq!(
        run.samples, embedded,
        "the fallback produces exactly the embedded model's output"
    );
}

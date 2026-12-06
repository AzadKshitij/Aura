//! Tests for the model-backend seam and registry (D-19).
//!
//! These prove that the embedded model is reached through a trait object held by
//! [`ModelRegistry`], that a second backend can be registered and chosen as the
//! default without touching the UI or document layer, and that a backend which
//! fails is reported with a typed error and falls back explicitly.

use aura_ai::{DenoiseBackend, DenoiseError, ModelInfo, ModelRegistry, RnNoiseBackend};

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

#[test]
fn the_registry_lists_the_embedded_model() {
    let registry = aura_ai::registry();
    assert_eq!(
        registry.models().len(),
        1,
        "exactly one backend is installed"
    );

    let listed = registry.models()[0].info();
    assert_eq!(
        listed,
        aura_ai::model_info(),
        "listed info matches the free fn"
    );

    assert_eq!(listed.name, "RNNoise");
    assert_eq!(listed.version, "0.5.2");
    assert_eq!(listed.size_bytes, 87_521);
    assert_eq!(listed.sample_rate, 48_000);
    assert!(registry.is_available(), "a non-empty registry is available");
    assert!(
        registry.default_model().available(),
        "the embedded model is always available"
    );
}

#[test]
fn the_backend_is_exercised_through_the_registry() {
    let registry = aura_ai::registry();
    let input = noise(9_600, 3); // 200 ms

    let first = registry.denoise(&input, RATE, -18.0);
    let second = registry.denoise(&input, RATE, -18.0);

    assert_eq!(first.len(), input.len(), "length is preserved");
    assert!(
        first.iter().all(|sample| sample.is_finite()),
        "output is finite"
    );
    assert_eq!(first, second, "identical input is bit-identical");

    // The same result through the trait object itself, not the free function.
    let via_trait = registry
        .default_model()
        .denoise(&input, RATE, -18.0)
        .expect("embedded denoise succeeds");
    assert_eq!(
        via_trait, first,
        "the default model's trait method is the registry's path"
    );
}

/// A test-only backend that returns its input unchanged, proving the seam.
struct DoubleBackend;

/// A test-only backend that always fails, standing in for a broken tool.
struct FailingBackend;

static DOUBLE: DoubleBackend = DoubleBackend;
static FAILING: FailingBackend = FailingBackend;
static EMBEDDED: RnNoiseBackend = RnNoiseBackend;

impl DenoiseBackend for DoubleBackend {
    fn info(&self) -> ModelInfo {
        ModelInfo {
            name: "Double",
            version: "test",
            size_bytes: 0,
            sample_rate: RATE,
        }
    }

    fn denoise(
        &self,
        input: &[f32],
        _sample_rate: u32,
        _reduction_db: f32,
    ) -> Result<Vec<f32>, DenoiseError> {
        Ok(input.to_vec())
    }
}

impl DenoiseBackend for FailingBackend {
    fn info(&self) -> ModelInfo {
        ModelInfo {
            name: "Failing",
            version: "test",
            size_bytes: 0,
            sample_rate: RATE,
        }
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
        Err(DenoiseError::Process {
            code: Some(1),
            stderr: "boom".into(),
        })
    }
}

#[test]
fn a_second_backend_can_be_registered_without_touching_the_ui() {
    let registry = ModelRegistry::new(vec![&EMBEDDED, &DOUBLE]);
    assert_eq!(registry.models().len(), 2, "both backends are listed");
    assert_eq!(
        registry.default_model().info().name,
        "RNNoise",
        "the first backend stays the default"
    );

    let input = noise(4_800, 7);
    let with_double =
        ModelRegistry::with_default(vec![&EMBEDDED, &DOUBLE], 1).expect("index 1 is in range");
    assert_eq!(
        with_double.denoise(&input, RATE, -18.0),
        input,
        "the selected backend's processing is used"
    );

    assert!(
        ModelRegistry::with_default(vec![&EMBEDDED, &DOUBLE], 2).is_none(),
        "an out-of-range default is rejected instead of panicking"
    );
}

#[test]
fn a_registered_external_backend_is_used_without_touching_doc_or_ui() {
    let input = noise(4_800, 11);
    let registry =
        ModelRegistry::with_default(vec![&DOUBLE, &EMBEDDED], 0).expect("index 0 is in range");

    assert_eq!(
        registry.denoise(&input, RATE, -18.0),
        input,
        "the mock backend's output comes back through the plain denoise call"
    );

    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(
        run.backend,
        DOUBLE.info().name,
        "the run names the backend that produced the samples"
    );
    assert_eq!(run.samples, input);
    assert!(
        run.failures.is_empty(),
        "nothing failed, so the embedded model never ran"
    );
}

#[test]
fn a_failing_default_falls_back_to_the_embedded_model() {
    let input = noise(9_600, 13);
    let registry =
        ModelRegistry::with_default(vec![&FAILING, &EMBEDDED], 0).expect("index 0 is in range");

    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(
        run.backend, "RNNoise",
        "the second backend is tried after the default fails"
    );
    assert_eq!(run.failures.len(), 1, "the default's failure is recorded");
    assert_eq!(run.failures[0].0, FAILING.info().name);
    assert_eq!(
        run.failures[0].1,
        DenoiseError::Process {
            code: Some(1),
            stderr: "boom".into()
        },
        "the failure keeps the tool's exit code and message"
    );

    let embedded = EMBEDDED
        .denoise(&input, RATE, -18.0)
        .expect("embedded denoise succeeds");
    assert_eq!(
        run.samples, embedded,
        "the fallback produces exactly the embedded model's output"
    );

    assert_eq!(
        registry
            .try_denoise(&input, RATE, -18.0)
            .expect("fallback succeeds"),
        embedded,
        "try_denoise takes the same fallback path"
    );
}

#[test]
fn all_backends_failing_returns_input_unchanged_and_reports_failures() {
    let input = noise(4_800, 17);
    let registry = ModelRegistry::new(vec![&FAILING]);

    let run = registry.run(&input, RATE, -18.0);
    assert_eq!(run.samples, input, "a broken tool never loses the take");
    assert_eq!(run.backend, "none", "no backend produced the samples");
    assert_eq!(
        run.failures.len(),
        1,
        "the only backend's failure is listed"
    );
    assert_eq!(run.failures[0].0, FAILING.info().name);
    assert!(
        registry
            .try_denoise(&input, RATE, -18.0)
            .is_err_and(|error| matches!(error, DenoiseError::Process { code: Some(1), .. })),
        "try_denoise reports the typed error instead of falling back to silence"
    );
}

//! Input sanitisation shared by the cleanup processors.
//!
//! Audio is nominally in `-1..=1`. Clamping working samples to a documented
//! safe range keeps the FFT and filter arithmetic far from `f32` overflow while
//! leaving any real signal untouched. Non-finite samples are treated as
//! silence, matching the promise that the output is always finite.

/// Working-sample range. Far above any real audio, far below `f32` overflow.
pub(crate) const SAFE_SAMPLE_LIMIT: f32 = 16.0;

/// Clamp a finite sample to [`SAFE_SAMPLE_LIMIT`]; map NaN/Inf to silence.
pub(crate) fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-SAFE_SAMPLE_LIMIT, SAFE_SAMPLE_LIMIT)
    } else {
        0.0
    }
}

/// Clamp an amount to `0..=100`; a non-finite value falls back to `default`.
pub(crate) fn sanitize_amount(amount: f32, default: f32) -> f32 {
    if amount.is_finite() {
        amount.clamp(0.0, 100.0)
    } else {
        default
    }
}

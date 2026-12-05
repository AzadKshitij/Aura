//! Second-order IIR (biquad) building blocks, RBJ cookbook coefficients.
//!
//! Coefficients and state are `f64` so low-frequency notches keep their
//! precision; samples go in and out as `f32`. A biquad starts at rest, so a
//! zero input produces a bit-exact zero output.

#[derive(Clone, Copy)]
pub(crate) struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn from_coefficients(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Clamp a design frequency to a safe band below Nyquist.
    fn clamp_freq(sample_rate: f32, freq: f32) -> Option<f64> {
        if sample_rate <= 0.0 || freq <= 0.0 {
            return None;
        }
        let nyquist = 0.5 * sample_rate as f64;
        let f = (freq as f64).clamp(1.0, 0.49 * sample_rate as f64);
        // Reject designs that collapse onto DC or Nyquist.
        if !(f > 0.0 && f < nyquist) {
            return None;
        }
        Some(f)
    }

    pub(crate) fn notch(sample_rate: f32, freq: f32, q: f64) -> Self {
        let Some(f) = Self::clamp_freq(sample_rate, freq) else {
            return Self::identity();
        };
        let w0 = 2.0 * std::f64::consts::PI * f / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from_coefficients(1.0, -2.0 * cos, 1.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    pub(crate) fn low_pass(sample_rate: f32, freq: f32, q: f64) -> Self {
        let Some(f) = Self::clamp_freq(sample_rate, freq) else {
            return Self::identity();
        };
        let w0 = 2.0 * std::f64::consts::PI * f / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let b1 = 1.0 - cos;
        let b0 = 0.5 * b1;
        Self::from_coefficients(b0, b1, b0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    pub(crate) fn high_pass(sample_rate: f32, freq: f32, q: f64) -> Self {
        let Some(f) = Self::clamp_freq(sample_rate, freq) else {
            return Self::identity();
        };
        let w0 = 2.0 * std::f64::consts::PI * f / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let b1 = -(1.0 + cos);
        let b0 = -0.5 * b1;
        Self::from_coefficients(b0, b1, b0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    /// Direct Form II transposed, one sample in, one sample out.
    pub(crate) fn process(&mut self, x: f32) -> f32 {
        let x = x as f64;
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y as f32
    }
}

#[cfg(test)]
mod tests {
    use super::Biquad;

    #[test]
    fn identity_biquad_passes_samples() {
        let mut b = Biquad::identity();
        assert_eq!(b.process(0.25), 0.25);
        assert_eq!(b.process(-3.0), -3.0);
    }

    #[test]
    fn notch_removes_its_center_frequency() {
        let sample_rate = 48_000.0;
        let mut b = Biquad::notch(sample_rate, 50.0, 30.0);
        let mut peak = 0.0f32;
        for i in 0..96_000 {
            let t = i as f32 / sample_rate;
            let y = b.process((2.0 * std::f32::consts::PI * 50.0 * t).sin());
            if i > 72_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!(peak < 0.01, "notch leaked {peak}");
    }
}

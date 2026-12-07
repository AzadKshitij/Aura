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

    /// RBJ shelf bandwidth term: `sin(w0)/2 · sqrt((A + 1/A)(1/S − 1) + 2)`.
    fn shelf_alpha(a: f64, sin: f64, slope: f64) -> f64 {
        let slope = if slope.is_finite() && slope > 0.0 {
            slope
        } else {
            1.0
        };
        0.5 * sin * ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0).sqrt()
    }

    /// RBJ low shelf. `slope` is the shelf slope `S` (`1.0` is the classic shelf).
    pub(crate) fn low_shelf(sample_rate: f32, freq: f32, gain_db: f32, slope: f64) -> Self {
        if !gain_db.is_finite() || gain_db.abs() < 1e-4 {
            return Self::identity();
        }
        let Some(f) = Self::clamp_freq(sample_rate, freq) else {
            return Self::identity();
        };
        let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let beta = 2.0 * a.sqrt() * Self::shelf_alpha(a, sin, slope);
        let b0 = a * ((a + 1.0) - (a - 1.0) * cos + beta);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos - beta);
        let a0 = (a + 1.0) + (a - 1.0) * cos + beta;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos);
        let a2 = (a + 1.0) + (a - 1.0) * cos - beta;
        Self::from_coefficients(b0, b1, b2, a0, a1, a2)
    }

    /// RBJ peaking EQ with centre `freq` and quality `q`.
    pub(crate) fn peaking_eq(sample_rate: f32, freq: f32, gain_db: f32, q: f64) -> Self {
        if !gain_db.is_finite() || gain_db.abs() < 1e-4 {
            return Self::identity();
        }
        let Some(f) = Self::clamp_freq(sample_rate, freq) else {
            return Self::identity();
        };
        let q = if q.is_finite() && q > 0.0 { q } else { 1.0 };
        let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos;
        let a2 = 1.0 - alpha / a;
        Self::from_coefficients(b0, b1, b2, a0, a1, a2)
    }

    /// RBJ high shelf. `slope` is the shelf slope `S` (`1.0` is the classic shelf).
    pub(crate) fn high_shelf(sample_rate: f32, freq: f32, gain_db: f32, slope: f64) -> Self {
        if !gain_db.is_finite() || gain_db.abs() < 1e-4 {
            return Self::identity();
        }
        let Some(f) = Self::clamp_freq(sample_rate, freq) else {
            return Self::identity();
        };
        let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f / sample_rate as f64;
        let (sin, cos) = w0.sin_cos();
        let beta = 2.0 * a.sqrt() * Self::shelf_alpha(a, sin, slope);
        let b0 = a * ((a + 1.0) + (a - 1.0) * cos + beta);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos - beta);
        let a0 = (a + 1.0) - (a - 1.0) * cos + beta;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos);
        let a2 = (a + 1.0) - (a - 1.0) * cos - beta;
        Self::from_coefficients(b0, b1, b2, a0, a1, a2)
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

//! Minimal in-place radix-2 complex FFT for the spectral noise gate.
//!
//! No external dependency, deterministic, and safe for the `forbid(unsafe_code)`
//! crate. Sizes are powers of two (256..=4096 in practice).

/// Precomputed bit-reversal and twiddle tables for one transform size.
pub(crate) struct Fft {
    len: usize,
    rev: Vec<u32>,
    cos: Vec<f32>,
    sin: Vec<f32>,
}

impl Fft {
    pub(crate) fn new(len: usize) -> Self {
        assert!(len.is_power_of_two(), "FFT length must be a power of two");
        assert!(len >= 2, "FFT length must be at least 2");
        let bits = len.trailing_zeros();
        let rev = (0..len)
            .map(|i| (i as u32).reverse_bits() >> (32 - bits))
            .collect();
        let half = len / 2;
        let mut cos = Vec::with_capacity(half);
        let mut sin = Vec::with_capacity(half);
        for k in 0..half {
            let angle = 2.0 * std::f64::consts::PI * k as f64 / len as f64;
            cos.push(angle.cos() as f32);
            sin.push(angle.sin() as f32);
        }
        Self { len, rev, cos, sin }
    }

    pub(crate) fn forward(&self, re: &mut [f32], im: &mut [f32]) {
        self.transform(re, im, false);
    }

    pub(crate) fn inverse(&self, re: &mut [f32], im: &mut [f32]) {
        self.transform(re, im, true);
    }

    fn transform(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        let n = self.len;
        debug_assert_eq!(re.len(), n);
        debug_assert_eq!(im.len(), n);

        for (i, &rev) in self.rev.iter().enumerate() {
            let j = rev as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }

        let mut size = 2;
        while size <= n {
            let half = size / 2;
            let step = n / size;
            for start in (0..n).step_by(size) {
                for k in 0..half {
                    let tw = k * step;
                    let (wr, wi) = if inverse {
                        (self.cos[tw], self.sin[tw])
                    } else {
                        (self.cos[tw], -self.sin[tw])
                    };
                    let a = start + k;
                    let b = a + half;
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            size *= 2;
        }

        if inverse {
            let scale = 1.0 / n as f32;
            for value in re.iter_mut() {
                *value *= scale;
            }
            for value in im.iter_mut() {
                *value *= scale;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Fft;

    #[test]
    fn forward_then_inverse_is_identity() {
        let n = 64;
        let fft = Fft::new(n);
        let original: Vec<f32> = (0..n).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut re = original.clone();
        let mut im = vec![0.0; n];
        fft.forward(&mut re, &mut im);
        fft.inverse(&mut re, &mut im);
        for (a, b) in original.iter().zip(re.iter()) {
            assert!((a - b).abs() < 1e-5, "{a} vs {b}");
        }
        for v in im {
            assert!(v.abs() < 1e-5);
        }
    }

    #[test]
    fn single_bin_tone_lands_in_one_bin() {
        let n = 64;
        let fft = Fft::new(n);
        let mut re: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 4.0 * i as f32 / n as f32).cos())
            .collect();
        let mut im = vec![0.0; n];
        fft.forward(&mut re, &mut im);
        let mags: Vec<f32> = re
            .iter()
            .zip(im.iter())
            .map(|(r, i)| (r * r + i * i).sqrt())
            .collect();
        let peak = mags
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap();
        assert!(peak == 4 || peak == 60, "peak landed in bin {peak}");
    }
}

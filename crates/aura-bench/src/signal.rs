//! Deterministic synthetic voice. No `rand` dependency: a fixed xorshift keeps
//! every run, and every machine, measuring the same samples.

use std::f32::consts::TAU;

struct Xorshift(u64);

impl Xorshift {
    /// Uniform in `-1.0..1.0`.
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }
}

/// Mono speech-like signal: a 120 Hz glottal source with harmonics, a syllable
/// envelope (about 4 per second with short pauses), a little sibilant noise, 50 Hz
/// mains hum and broadband room noise. Peaks stay below 0.9.
pub fn voice(secs: f64, sample_rate: u32, seed: u64) -> Vec<f32> {
    let frames = (secs * f64::from(sample_rate)) as usize;
    let rate = sample_rate as f32;
    let mut rng = Xorshift(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0x2545_F491_4F6C_DD1D));
    let mut out = Vec::with_capacity(frames);
    let mut sibilant = 0.0_f32;

    for n in 0..frames {
        let t = n as f32 / rate;

        // Syllables: rises and falls, with a gap every fourth one.
        let syllable = (t * 4.0).fract();
        let word = ((t * 1.0).fract() < 0.8) as u8 as f32;
        let envelope = (syllable * std::f32::consts::PI).sin().powi(2) * word;

        let f0 = 120.0 + 15.0 * (t * 0.7 * TAU).sin();
        let phase = f0 * t * TAU;
        let voiced: f32 = (1..=8)
            .map(|h| (phase * h as f32).sin() / h as f32)
            .sum::<f32>()
            * 0.25;

        // High-passed noise burst on the tail of some syllables stands in for "s".
        let white = rng.next();
        sibilant = 0.6 * sibilant + 0.4 * (white - 0.5 * sibilant);
        let ess = if syllable > 0.8 { sibilant * 0.15 } else { 0.0 };

        let hum = 0.01 * (50.0 * t * TAU).sin() + 0.004 * (100.0 * t * TAU).sin();
        let room = 0.006 * rng.next();

        out.push((voiced * envelope + ess * envelope + hum + room).clamp(-0.9, 0.9));
    }
    out
}

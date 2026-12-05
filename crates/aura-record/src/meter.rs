//! Peak/RMS level metering shared between the capture callback and the UI.

use std::sync::atomic::{AtomicU32, Ordering};

/// Current level of the captured signal.
///
/// Values are **not clamped**: a hot input can report a peak above `1.0` (for
/// example `1.5` for a signal 3.5 dB into full scale), because a meter that
/// hid that would hide clipping the caller may want to surface.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Level {
    /// Largest absolute sample value, not clamped to `1.0`.
    pub peak: f32,
    /// Root-mean-square of the block the callback most recently delivered.
    pub rms: f32,
}

impl Level {
    /// Level of one block of mono `f32` samples.
    ///
    /// Peak is `max(|sample|)`. RMS is `sqrt(mean(sample²))`, computed in
    /// `f64` so a long block cannot lose precision. Silence and an empty block
    /// are both `0.0`; a `NaN` sample never raises the peak.
    #[cfg(test)]
    pub(crate) fn of(samples: &[f32]) -> Self {
        let mut peak = 0.0_f32;
        let mut sum_squares = 0.0_f64;
        for &sample in samples {
            peak = peak.max(sample.abs());
            sum_squares += f64::from(sample) * f64::from(sample);
        }
        let rms = if samples.is_empty() {
            0.0
        } else {
            (sum_squares / samples.len() as f64).sqrt() as f32
        };
        Self { peak, rms }
    }
}

/// Meter state written by the callback and read by the UI, lock-free.
///
/// The two `AtomicU32`s hold `f32` bits. `peak` uses `fetch_max` as a
/// peak-hold: the callback raises it, and [`Meter::read`] swaps it back to zero,
/// so each read reports the loudest sample since the previous read while
/// `rms` reports the most recent callback block. `Relaxed` ordering is enough:
/// the meter is advisory display data, not a synchronization point for audio.
pub(crate) struct Meter {
    peak: AtomicU32,
    rms: AtomicU32,
}

impl Meter {
    pub(crate) fn new() -> Self {
        Self {
            peak: AtomicU32::new(0),
            rms: AtomicU32::new(0),
        }
    }

    /// Fold one block's level into the meter. Callback-safe: two atomics.
    pub(crate) fn observe(&self, level: Level) {
        // A peak is never negative, so its bit pattern orders like the number.
        self.peak.fetch_max(level.peak.to_bits(), Ordering::Relaxed);
        self.rms.store(level.rms.to_bits(), Ordering::Relaxed);
    }

    /// Read the meter, clearing the held peak. Always non-blocking.
    pub(crate) fn read(&self) -> Level {
        Level {
            peak: f32::from_bits(self.peak.swap(0, Ordering::Relaxed)),
            rms: f32::from_bits(self.rms.load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_peak_and_rms_of_a_known_block() {
        let level = Level::of(&[0.5, -0.5, 1.0, 0.0]);
        assert_eq!(level.peak, 1.0);
        let expected = (0.375_f64).sqrt() as f32;
        assert!(
            (level.rms - expected).abs() < 1e-6,
            "rms {0} should be {expected}",
            level.rms
        );
    }

    #[test]
    fn silence_is_zero() {
        let level = Level::of(&[0.0; 128]);
        assert_eq!(level.peak, 0.0);
        assert_eq!(level.rms, 0.0);
        assert_eq!(Level::of(&[]), Level::default(), "an empty block is silent");
    }

    #[test]
    fn a_silent_block_leaves_the_meter_at_zero() {
        let meter = Meter::new();
        meter.observe(Level::of(&[0.0; 32]));
        assert_eq!(
            meter.read(),
            Level::default(),
            "silence must not raise either value"
        );
    }

    #[test]
    fn values_above_one_are_not_clamped() {
        let level = Level::of(&[1.5, -1.5]);
        assert_eq!(level.peak, 1.5, "the meter shows over-full-scale peaks");
        assert_eq!(level.rms, 1.5);
    }

    #[test]
    fn nan_samples_do_not_poison_the_peak() {
        let level = Level::of(&[0.25, f32::NAN]);
        assert_eq!(level.peak, 0.25);
        assert!(level.rms.is_nan(), "the squared sum still sees the NaN");
    }

    #[test]
    fn read_holds_the_peak_until_the_next_read() {
        let meter = Meter::new();
        meter.observe(Level {
            peak: 0.4,
            rms: 0.1,
        });
        meter.observe(Level {
            peak: 0.8,
            rms: 0.2,
        });

        assert_eq!(
            meter.read(),
            Level {
                peak: 0.8,
                rms: 0.2
            }
        );
        assert_eq!(
            meter.read(),
            Level {
                peak: 0.0,
                rms: 0.2
            },
            "the peak is cleared, the last rms stays"
        );
    }

    #[test]
    fn a_fresh_meter_is_silent() {
        assert_eq!(Meter::new().read(), Level::default());
    }
}

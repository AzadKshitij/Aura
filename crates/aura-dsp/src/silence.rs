//! Dead-air detection for Truncate Silence (Slice 5).
//!
//! Finds contiguous silent pauses longer than `min_silence_secs` whose 10 ms
//! RMS stays below `threshold_db`, and returns the interior frame spans that
//! should be removed to shorten each pause to `keep_secs`.
//!
//! Removing the *middle* of each silent run leaves `keep_secs / 2` of natural
//! breath/room-tone padding on both sides of the splice so speech consonants
//! are never clipped and cuts stay click-free.

use std::ops::Range;

use crate::util::sanitize_sample;

/// Default silence threshold in dBFS.
pub const DEFAULT_SILENCE_THRESHOLD_DB: f32 = -40.0;
/// Minimum silence threshold in dBFS.
pub const SILENCE_THRESHOLD_MIN_DB: f32 = -60.0;
/// Maximum silence threshold in dBFS.
pub const SILENCE_THRESHOLD_MAX_DB: f32 = -20.0;

/// Default minimum pause duration to truncate, in seconds.
pub const DEFAULT_MIN_SILENCE_SECS: f32 = 0.8;
/// Minimum configurable pause threshold, in seconds.
pub const MIN_SILENCE_MIN_SECS: f32 = 0.3;
/// Maximum configurable pause threshold, in seconds.
pub const MIN_SILENCE_MAX_SECS: f32 = 3.0;

/// Default remaining pause duration after truncation, in seconds.
pub const DEFAULT_KEEP_SILENCE_SECS: f32 = 0.25;
/// Minimum configurable remaining pause duration, in seconds.
pub const KEEP_SILENCE_MIN_SECS: f32 = 0.05;
/// Maximum configurable remaining pause duration, in seconds.
pub const KEEP_SILENCE_MAX_SECS: f32 = 1.0;

/// Parameters for detecting removable dead-air pauses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SilenceSettings {
    /// RMS level below which a 10 ms window counts as silence (`-60..=-20 dB`, default `-40`).
    pub threshold_db: f32,
    /// Minimum contiguous silent pause length to shorten (`0.3..=3.0 s`, default `0.8`).
    pub min_silence_secs: f32,
    /// Silence left behind when a pause is shortened (`0.05..=1.0 s`, default `0.25`).
    pub keep_secs: f32,
}

impl Default for SilenceSettings {
    fn default() -> Self {
        Self {
            threshold_db: DEFAULT_SILENCE_THRESHOLD_DB,
            min_silence_secs: DEFAULT_MIN_SILENCE_SECS,
            keep_secs: DEFAULT_KEEP_SILENCE_SECS,
        }
    }
}

impl SilenceSettings {
    /// Clamp every field to its documented bounds, replacing non-finite values with defaults.
    pub fn sanitized(self) -> Self {
        let threshold_db = if self.threshold_db.is_finite() {
            self.threshold_db
                .clamp(SILENCE_THRESHOLD_MIN_DB, SILENCE_THRESHOLD_MAX_DB)
        } else {
            DEFAULT_SILENCE_THRESHOLD_DB
        };
        let min_silence_secs = if self.min_silence_secs.is_finite() {
            self.min_silence_secs
                .clamp(MIN_SILENCE_MIN_SECS, MIN_SILENCE_MAX_SECS)
        } else {
            DEFAULT_MIN_SILENCE_SECS
        };
        let keep_secs = if self.keep_secs.is_finite() {
            self.keep_secs
                .clamp(KEEP_SILENCE_MIN_SECS, KEEP_SILENCE_MAX_SECS)
        } else {
            DEFAULT_KEEP_SILENCE_SECS
        };
        Self {
            threshold_db,
            min_silence_secs,
            keep_secs,
        }
    }
}

/// Find non-overlapping frame ranges to delete in order to shorten every pause
/// longer than `settings.min_silence_secs` down to `settings.keep_secs`.
///
/// Returned ranges are sorted in ascending frame order and strictly interior
/// to each detected silent run. Callers applying them as ripple deletes should
/// iterate in reverse order so earlier frame indices remain valid.
pub fn find_removable_silences(
    samples: &[f32],
    sample_rate: u32,
    settings: SilenceSettings,
) -> Vec<Range<usize>> {
    if samples.is_empty() || sample_rate == 0 {
        return Vec::new();
    }
    let settings = settings.sanitized();
    if settings.keep_secs >= settings.min_silence_secs {
        return Vec::new();
    }

    let threshold = 10_f64.powf(f64::from(settings.threshold_db) / 20.0);
    // 10 ms RMS analysis blocks give crisp speech/pause boundaries without reacting to single
    // zero-crossings inside voiced vowels.
    let block_frames = (sample_rate as usize / 100).max(1);
    let min_frames =
        (f64::from(settings.min_silence_secs) * f64::from(sample_rate)).round() as usize;
    let keep_frames = (f64::from(settings.keep_secs) * f64::from(sample_rate)).round() as usize;

    if min_frames <= keep_frames || samples.len() < min_frames {
        return Vec::new();
    }

    // 10 ms hysteresis: a 1-block silent dip inside speech is ignored; require silence across
    // contiguous blocks.
    let total = samples.len();
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut silent_start: Option<usize> = None;

    let mut pos = 0;
    while pos < total {
        let end = (pos + block_frames).min(total);
        let rms = block_rms(&samples[pos..end]);
        if rms < threshold {
            if silent_start.is_none() {
                silent_start = Some(pos);
            }
        } else if let Some(start) = silent_start.take()
            && pos - start >= min_frames
        {
            runs.push(start..pos);
        }
        pos = end;
    }
    if let Some(start) = silent_start
        && total - start >= min_frames
    {
        runs.push(start..total);
    }

    let keep_left = keep_frames / 2;
    let keep_right = keep_frames - keep_left;
    let mut removable = Vec::with_capacity(runs.len());
    for run in runs {
        let cut_start = run.start + keep_left;
        let cut_end = run.end.saturating_sub(keep_right);
        if cut_end > cut_start {
            removable.push(cut_start..cut_end);
        }
    }
    removable
}

fn block_rms(block: &[f32]) -> f64 {
    if block.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = block
        .iter()
        .map(|&s| {
            let s = f64::from(sanitize_sample(s));
            s * s
        })
        .sum();
    (sum_sq / block.len() as f64).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    fn tone(seconds: f32, amp: f32) -> Vec<f32> {
        let n = (SR as f32 * seconds) as usize;
        (0..n)
            .map(|i| amp * (std::f32::consts::TAU * 300.0 * i as f32 / SR as f32).sin())
            .collect()
    }

    #[test]
    fn finds_long_pauses_and_keeps_padding_on_both_sides() {
        // 0.5 s speech, 1.5 s silence, 0.5 s speech, 0.4 s short pause, 0.5 s speech.
        let mut audio = Vec::new();
        audio.extend(tone(0.5, 0.3));
        audio.extend(vec![0.0_f32; (SR as f32 * 1.5) as usize]);
        audio.extend(tone(0.5, 0.3));
        audio.extend(vec![0.0_f32; (SR as f32 * 0.4) as usize]);
        audio.extend(tone(0.5, 0.3));

        let settings = SilenceSettings {
            threshold_db: -40.0,
            min_silence_secs: 0.8,
            keep_secs: 0.25,
        };
        let cuts = find_removable_silences(&audio, SR, settings);
        assert_eq!(cuts.len(), 1, "only the 1.5 s pause exceeds 0.8 s");

        let removed_secs = (cuts[0].end - cuts[0].start) as f64 / f64::from(SR);
        assert!(
            (removed_secs - 1.25).abs() < 0.03,
            "1.5 s shortened to 0.25 s should save ~1.25 s, got {removed_secs:.3} s"
        );
        // Both sides of the cut sit cleanly inside silence (0.5 s .. 2.0 s).
        assert!(cuts[0].start > (SR as usize) / 2);
        assert!(cuts[0].end < (SR as usize) * 2);
    }

    #[test]
    fn multiple_pauses_are_sorted_and_non_overlapping() {
        let mut audio = Vec::new();
        audio.extend(tone(0.3, 0.25));
        audio.extend(vec![0.0_f32; SR as usize]); // 1.0 s pause
        audio.extend(tone(0.3, 0.25));
        audio.extend(vec![0.0_f32; SR as usize * 2]); // 2.0 s pause
        audio.extend(tone(0.3, 0.25));

        let cuts = find_removable_silences(&audio, SR, SilenceSettings::default());
        assert_eq!(cuts.len(), 2);
        assert!(cuts[0].end < cuts[1].start);
    }

    #[test]
    fn keep_greater_or_equal_to_min_returns_empty() {
        let silence = vec![0.0_f32; SR as usize * 3];
        let settings = SilenceSettings {
            threshold_db: -40.0,
            min_silence_secs: 0.5,
            keep_secs: 0.6,
        };
        assert!(find_removable_silences(&silence, SR, settings).is_empty());
    }

    #[test]
    fn nan_and_empty_inputs_never_panic() {
        assert!(find_removable_silences(&[], SR, SilenceSettings::default()).is_empty());
        assert!(find_removable_silences(&[0.0; 1000], 0, SilenceSettings::default()).is_empty());

        let nan_settings = SilenceSettings {
            threshold_db: f32::NAN,
            min_silence_secs: f32::INFINITY,
            keep_secs: f32::NEG_INFINITY,
        };
        let silence = vec![0.0_f32; SR as usize * 4];
        let cuts = find_removable_silences(&silence, SR, nan_settings);
        assert_eq!(cuts.len(), 1);
    }
}

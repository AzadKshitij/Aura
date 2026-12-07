//! Aura waveform: peak pyramids, waveform geometry, hit testing.
//!
//! This crate has no UI or audio-device code. It turns a mono sample slice into
//! a min/max peak pyramid the editor draws from, and maps between time and
//! horizontal pixels for the timeline (MOD-03, EDT-02, EDT-09).

#![forbid(unsafe_code)]

/// Frames per bucket in the finest peak level.
pub const BASE_BUCKET_FRAMES: usize = 256;

/// One level of the peak pyramid.
///
/// Bucket `i` covers frames `[i * bucket_frames(), (i + 1) * bucket_frames())`,
/// clamped to the end of the take, so the last bucket may be partial. `min()`
/// and `max()` always have the same length and are ordered by bucket.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeakLevel {
    min: Vec<f32>,
    max: Vec<f32>,
    bucket_frames: usize,
}

impl PeakLevel {
    fn new(min: Vec<f32>, max: Vec<f32>, bucket_frames: usize) -> Self {
        debug_assert_eq!(min.len(), max.len());
        Self {
            min,
            max,
            bucket_frames,
        }
    }

    /// Number of buckets in this level.
    pub fn len(&self) -> usize {
        self.min.len()
    }

    /// Whether this level has no buckets (only possible for an empty take).
    pub fn is_empty(&self) -> bool {
        self.min.is_empty()
    }

    /// Number of frames covered by one bucket at this level.
    pub fn bucket_frames(&self) -> usize {
        self.bucket_frames
    }

    /// Minimum sample value per bucket.
    pub fn min(&self) -> &[f32] {
        &self.min
    }

    /// Maximum sample value per bucket.
    pub fn max(&self) -> &[f32] {
        &self.max
    }

    /// `(min, max)` for bucket `index`, or `None` when out of range.
    pub fn get(&self, index: usize) -> Option<(f32, f32)> {
        Some((*self.min.get(index)?, *self.max.get(index)?))
    }

    /// Minimum for bucket `index`, or `None` when out of range.
    pub fn min_at(&self, index: usize) -> Option<f32> {
        self.min.get(index).copied()
    }

    /// Maximum for bucket `index`, or `None` when out of range.
    pub fn max_at(&self, index: usize) -> Option<f32> {
        self.max.get(index).copied()
    }
}

/// A multi-level min/max peak pyramid for one mono take.
///
/// The base level uses buckets of [`BASE_BUCKET_FRAMES`] frames; every higher
/// level halves the resolution by merging pairs of buckets. Building stops at
/// the first level with a single bucket, which covers the whole take. Every
/// level covers every frame, including the partial last bucket.
///
/// Non-finite samples (`NaN`, `+inf`, `-inf`) are treated as `0.0` while
/// building, so no level ever contains `NaN` or infinity. Finite values outside
/// `[-1, 1]` are preserved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Peaks {
    sample_rate: u32,
    frames: usize,
    levels: Vec<PeakLevel>,
}

impl Peaks {
    /// Build a pyramid from mono `samples`.
    ///
    /// An empty slice produces a pyramid with no levels; every accessor handles
    /// that case. A sample rate of `0` is allowed and makes
    /// [`duration_secs`](Self::duration_secs) return `0.0`.
    pub fn build(samples: &[f32], sample_rate: u32) -> Self {
        let frames = samples.len();
        let mut levels = Vec::new();
        if frames > 0 {
            let mut level = base_level(samples);
            loop {
                let done = level.len() <= 1;
                let next = if done {
                    None
                } else {
                    Some(merge_pairs(&level))
                };
                levels.push(level);
                match next {
                    Some(next) => level = next,
                    None => break,
                }
            }
        }
        Self {
            sample_rate,
            frames,
            levels,
        }
    }

    /// Number of frames in the take.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sample rate used by [`duration_secs`](Self::duration_secs).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Take duration in seconds, or `0.0` when empty or the sample rate is `0`.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames as f64 / self.sample_rate as f64
        }
    }

    /// Whether the take has no samples.
    pub fn is_empty(&self) -> bool {
        self.frames == 0
    }

    /// All pyramid levels, finest first.
    pub fn levels(&self) -> &[PeakLevel] {
        &self.levels
    }

    /// Level at `index`, finest first.
    pub fn level(&self, index: usize) -> Option<&PeakLevel> {
        self.levels.get(index)
    }

    /// Pick the level to draw when one column spans `frames_per_column` frames.
    ///
    /// Returns the coarsest level whose bucket still fits inside one column
    /// (`bucket_frames() <= frames_per_column`), so a column reads about one
    /// bucket and is never blurrier than the column. When even the base bucket
    /// is larger than the column, the base level is returned. A `NaN` or
    /// non-positive span also falls back to the base level; an infinite span
    /// selects the coarsest level.
    ///
    /// Returns `None` for an empty take.
    pub fn level_for_span(&self, frames_per_column: f32) -> Option<&PeakLevel> {
        let base = self.levels.first()?;
        if frames_per_column.is_nan() || frames_per_column <= 0.0 {
            return Some(base);
        }
        let mut chosen = base;
        for level in &self.levels {
            if level.bucket_frames() as f32 <= frames_per_column {
                chosen = level;
            } else {
                break;
            }
        }
        Some(chosen)
    }

    /// Aggregate min/max over `[start_frame, end_frame)` into exactly `columns`
    /// pairs for drawing.
    ///
    /// Frames are clamped to the take. If the range is empty or inverted, the
    /// result is `columns` zero pairs. `columns == 0` returns an empty vector.
    /// Buckets are aggregated at the base resolution, so a column boundary that
    /// falls inside a base bucket includes that whole bucket (at most
    /// [`BASE_BUCKET_FRAMES`] frames of bleed).
    pub fn columns(&self, start_frame: usize, end_frame: usize, columns: usize) -> Vec<(f32, f32)> {
        if columns == 0 {
            return Vec::new();
        }
        let start = start_frame.min(self.frames);
        let end = end_frame.min(self.frames);
        if start >= end || self.levels.is_empty() {
            return vec![(0.0, 0.0); columns];
        }

        let span = end - start;
        let base = &self.levels[0];
        let mut out = Vec::with_capacity(columns);
        for index in 0..columns {
            let c0 = start + ((span as f64 * index as f64) / columns as f64).floor() as usize;
            let c1 = start + ((span as f64 * (index + 1) as f64) / columns as f64).floor() as usize;
            let b0 = c0 / base.bucket_frames();
            let mut b1 = c1.div_ceil(base.bucket_frames());
            if b1 <= b0 {
                b1 = b0 + 1;
            }
            let b1 = b1.min(base.len());
            match self.bucket_range(b0, b1) {
                Some(pair) => out.push(pair),
                None => out.push((0.0, 0.0)),
            }
        }
        out
    }

    /// Min/max over base buckets `[start_bucket, end_bucket)` using pyramid
    /// nodes, so the cost is logarithmic rather than linear in the range.
    fn bucket_range(&self, start_bucket: usize, end_bucket: usize) -> Option<(f32, f32)> {
        let base = self.levels.first()?;
        let end = end_bucket.min(base.len());
        let start = start_bucket.min(end);
        if start >= end {
            return None;
        }

        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        let mut pos = start;
        let top = self.levels.len() - 1;
        while pos < end {
            let mut level_index = top;
            while level_index > 0 {
                let size = 1usize << level_index;
                if pos % size == 0 && size <= end - pos {
                    break;
                }
                level_index -= 1;
            }
            let size = 1usize << level_index;
            let level = &self.levels[level_index];
            if let Some((node_min, node_max)) = level.get(pos / size) {
                lo = lo.min(node_min);
                hi = hi.max(node_max);
            }
            pos += size;
        }

        if lo.is_finite() && hi.is_finite() {
            Some((lo, hi))
        } else {
            None
        }
    }
}

fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

fn base_level(samples: &[f32]) -> PeakLevel {
    let buckets = samples.len().div_ceil(BASE_BUCKET_FRAMES);
    let mut min = Vec::with_capacity(buckets);
    let mut max = Vec::with_capacity(buckets);
    for chunk in samples.chunks(BASE_BUCKET_FRAMES) {
        let (lo, hi) =
            chunk
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &sample| {
                    let sample = sanitize(sample);
                    (lo.min(sample), hi.max(sample))
                });
        min.push(lo);
        max.push(hi);
    }
    PeakLevel::new(min, max, BASE_BUCKET_FRAMES)
}

fn merge_pairs(level: &PeakLevel) -> PeakLevel {
    let mut min = Vec::with_capacity(level.len().div_ceil(2));
    let mut max = Vec::with_capacity(min.capacity());
    for (mins, maxes) in level.min().chunks(2).zip(level.max().chunks(2)) {
        let lo = mins[0].min(mins.get(1).copied().unwrap_or(mins[0]));
        let hi = maxes[0].max(maxes.get(1).copied().unwrap_or(maxes[0]));
        min.push(lo);
        max.push(hi);
    }
    PeakLevel::new(min, max, level.bucket_frames().saturating_mul(2))
}

/// A left-to-right timeline mapping.
///
/// The origin is the left edge: `x = 0` is time `0` and `x = width` is
/// `duration_secs`; time increases to the right. This is the coordinate part of
/// MOD-03, EDT-02 and EDT-09 (selection and zoom are view state).
///
/// Non-finite or negative construction inputs are treated as zero. A `NaN`
/// lookup maps to `0.0`; infinite lookups clamp to the nearest edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timeline {
    duration_secs: f64,
    width: f32,
}

impl Timeline {
    /// Create a timeline for `duration_secs` drawn across `width` pixels.
    pub fn new(duration_secs: f64, width: f32) -> Self {
        Self {
            duration_secs: if duration_secs.is_finite() && duration_secs > 0.0 {
                duration_secs
            } else {
                0.0
            },
            width: if width.is_finite() && width > 0.0 {
                width
            } else {
                0.0
            },
        }
    }

    /// Duration covered by the timeline, in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.duration_secs
    }

    /// Width of the timeline, in pixels.
    pub fn width(&self) -> f32 {
        self.width
    }

    /// Map `secs` to a horizontal pixel, clamped to `[0, width]`.
    ///
    /// Returns `0.0` for a `NaN` time, a zero-width timeline or a zero duration.
    pub fn time_to_x(&self, secs: f64) -> f32 {
        if secs.is_nan() || self.duration_secs <= 0.0 || self.width <= 0.0 {
            return 0.0;
        }
        let secs = secs.clamp(0.0, self.duration_secs);
        (secs / self.duration_secs * self.width as f64) as f32
    }

    /// Map a horizontal pixel to seconds, clamped to `[0, duration_secs]`.
    ///
    /// Returns `0.0` for a `NaN` position, a zero-width timeline or a zero
    /// duration.
    pub fn x_to_time(&self, x: f32) -> f64 {
        if x.is_nan() || self.width <= 0.0 || self.duration_secs <= 0.0 {
            return 0.0;
        }
        let x = x.clamp(0.0, self.width);
        (x as f64 / self.width as f64) * self.duration_secs
    }

    /// Hit test a horizontal pixel, returning the time and frame under it.
    ///
    /// The frame uses `floor(seconds * sample_rate)`, matching
    /// [`x_to_time`](Self::x_to_time). A sample rate of `0` yields frame `0`.
    pub fn hit_test(&self, x: f32, sample_rate: u32) -> HitTest {
        let seconds = self.x_to_time(x);
        let frame = if sample_rate == 0 {
            0
        } else {
            (seconds * sample_rate as f64).floor() as usize
        };
        HitTest { seconds, frame }
    }

    /// Frame index under `x`; shorthand for [`hit_test`](Self::hit_test).
    pub fn frame_at_x(&self, x: f32, sample_rate: u32) -> usize {
        self.hit_test(x, sample_rate).frame
    }
}

/// Result of hit testing a horizontal pixel on a [`Timeline`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitTest {
    /// Time under the pointer, identical to [`Timeline::x_to_time`].
    pub seconds: f64,
    /// Frame index at `seconds`; `0` when the sample rate is `0`.
    pub frame: usize,
}

/// Incremental min/max peak accumulator for live recording (REC-06).
///
/// Groups incoming mono samples into fixed [`BASE_BUCKET_FRAMES`] buckets in
/// $O(1)$ per sample so the Record screen can draw a scrolling waveform at
/// 30 fps without rebuilding a full [`Peaks`] pyramid on every frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LivePeaks {
    sample_rate: u32,
    frames: usize,
    buckets: Vec<(f32, f32)>,
    current_min: f32,
    current_max: f32,
    current_count: usize,
}

impl LivePeaks {
    /// Create an empty live-peak accumulator for audio at `sample_rate`.
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            frames: 0,
            buckets: Vec::new(),
            current_min: f32::INFINITY,
            current_max: f32::NEG_INFINITY,
            current_count: 0,
        }
    }

    /// Append mono samples from a capture block. Non-finite samples become `0.0`.
    pub fn push(&mut self, samples: &[f32]) {
        for &raw in samples {
            let sample = sanitize(raw);
            self.current_min = self.current_min.min(sample);
            self.current_max = self.current_max.max(sample);
            self.current_count += 1;
            self.frames += 1;
            if self.current_count == BASE_BUCKET_FRAMES {
                self.buckets.push((self.current_min, self.current_max));
                self.current_min = f32::INFINITY;
                self.current_max = f32::NEG_INFINITY;
                self.current_count = 0;
            }
        }
    }

    /// Total frames pushed so far.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sample rate in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Duration pushed so far in seconds.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames as f64 / f64::from(self.sample_rate)
        }
    }

    /// Number of buckets (including any in-progress partial trailing bucket).
    pub fn bucket_count(&self) -> usize {
        self.buckets.len() + usize::from(self.current_count > 0)
    }

    /// Bucket `(min, max)` at `index`, covering completed and trailing partial buckets.
    pub fn bucket(&self, index: usize) -> Option<(f32, f32)> {
        if let Some(&pair) = self.buckets.get(index) {
            Some(pair)
        } else if index == self.buckets.len() && self.current_count > 0 {
            Some((self.current_min, self.current_max))
        } else {
            None
        }
    }

    /// Aggregate min/max over `[start_frame, end_frame)` into `columns` pairs.
    ///
    /// Frames past [`Self::frames`] return `(0.0, 0.0)`, which lets the live
    /// recorder keep the head at 70% of the canvas with blank paper ahead of it.
    pub fn columns(&self, start_frame: usize, end_frame: usize, columns: usize) -> Vec<(f32, f32)> {
        if columns == 0 {
            return Vec::new();
        }
        if start_frame >= end_frame || self.frames == 0 {
            return vec![(0.0, 0.0); columns];
        }

        let span = end_frame - start_frame;
        let total_buckets = self.bucket_count();
        let mut out = Vec::with_capacity(columns);
        for index in 0..columns {
            let c0 = start_frame + ((span as f64 * index as f64) / columns as f64).floor() as usize;
            let c1 = start_frame
                + ((span as f64 * (index + 1) as f64) / columns as f64).floor() as usize;
            if c0 >= self.frames {
                out.push((0.0, 0.0));
                continue;
            }
            let b0 = c0 / BASE_BUCKET_FRAMES;
            let b1 = c1
                .max(c0 + 1)
                .div_ceil(BASE_BUCKET_FRAMES)
                .min(total_buckets);
            let mut lo = f32::INFINITY;
            let mut hi = f32::NEG_INFINITY;
            for b in b0..b1 {
                if let Some((b_min, b_max)) = self.bucket(b) {
                    lo = lo.min(b_min);
                    hi = hi.max(b_max);
                }
            }
            if lo.is_finite() && hi.is_finite() {
                out.push((lo, hi));
            } else {
                out.push((0.0, 0.0));
            }
        }
        out
    }
}

/// Find the nearest zero crossing to `frame` within `±max_radius` frames in
/// mono `samples` (EDT-03).
///
/// A frame `i` counts as a zero crossing when `samples[i] == 0.0` or when
/// `samples[i - 1]` and `samples[i]` straddle zero. Returns `None` if no
/// crossing exists within the window.
pub fn snap_zero_crossing(samples: &[f32], frame: usize, max_radius: usize) -> Option<usize> {
    snap_zero_crossing_interleaved(samples, 1, frame, max_radius)
}

/// Find the nearest zero crossing to `frame` within `±max_radius` frames in
/// interleaved `samples` with `channels` channels (probing channel 0).
pub fn snap_zero_crossing_interleaved(
    samples: &[f32],
    channels: usize,
    frame: usize,
    max_radius: usize,
) -> Option<usize> {
    if channels == 0 || samples.len() < channels {
        return None;
    }
    let total_frames = samples.len() / channels;
    if total_frames < 2 {
        return None;
    }
    let center = frame.min(total_frames - 1);
    let is_crossing = |idx: usize| -> bool {
        let curr = sanitize(samples[idx * channels]);
        if curr == 0.0 {
            return true;
        }
        if idx == 0 {
            return false;
        }
        let prev = sanitize(samples[(idx - 1) * channels]);
        (prev < 0.0 && curr > 0.0) || (prev > 0.0 && curr < 0.0)
    };

    for offset in 0..=max_radius {
        if let Some(left) = center.checked_sub(offset)
            && is_crossing(left)
        {
            return Some(left);
        }
        if offset > 0 {
            let right = center.saturating_add(offset);
            if right < total_frames && is_crossing(right) {
                return Some(right);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impulse_appears_in_exactly_the_buckets_that_cover_it() {
        let mut samples = vec![0.0f32; 1000];
        samples[300] = 1.0;
        let peaks = Peaks::build(&samples, 48_000);

        for (level_index, level) in peaks.levels().iter().enumerate() {
            for (bucket, (&min, &max)) in level.min().iter().zip(level.max()).enumerate() {
                let start = bucket * level.bucket_frames();
                let end = (start + level.bucket_frames()).min(peaks.frames());
                let covers = (start..end).contains(&300);
                assert_eq!(
                    max,
                    if covers { 1.0 } else { 0.0 },
                    "level {level_index} bucket {bucket}"
                );
                assert_eq!(min, 0.0, "level {level_index} bucket {bucket}");
            }
        }
    }

    #[test]
    fn silence_is_zero_at_every_bucket() {
        let peaks = Peaks::build(&vec![0.0f32; 1000], 48_000);
        for level in peaks.levels() {
            assert!(level.min().iter().all(|&value| value == 0.0));
            assert!(level.max().iter().all(|&value| value == 0.0));
        }
    }

    #[test]
    fn ramp_bucket_boundaries_match_hand_computed_values() {
        let samples: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let peaks = Peaks::build(&samples, 48_000);
        let base = peaks.level(0).expect("base level");

        assert_eq!(base.len(), 4);
        let expected = [(0.0, 255.0), (256.0, 511.0), (512.0, 767.0), (768.0, 999.0)];
        for (bucket, &(min, max)) in expected.iter().enumerate() {
            assert_eq!(base.min_at(bucket), Some(min));
            assert_eq!(base.max_at(bucket), Some(max));
        }

        let level_one = peaks.level(1).expect("second level");
        assert_eq!(level_one.len(), 2);
        assert_eq!(level_one.get(0), Some((0.0, 511.0)));
        assert_eq!(level_one.get(1), Some((512.0, 999.0)));
    }

    #[test]
    fn every_level_covers_every_sample_with_no_tail_gap() {
        for len in [0usize, 1, 255, 256, 257, 1000] {
            let samples = vec![0.0f32; len];
            let peaks = Peaks::build(&samples, 48_000);
            if len == 0 {
                assert!(peaks.levels().is_empty());
                continue;
            }
            for level in peaks.levels() {
                assert_eq!(level.len(), len.div_ceil(level.bucket_frames()));
                for frame in 0..len {
                    let bucket = frame / level.bucket_frames();
                    assert!(bucket < level.len());
                    let start = bucket * level.bucket_frames();
                    let end = (start + level.bucket_frames()).min(len);
                    assert!((start..end).contains(&frame));
                }
            }
        }
    }

    #[test]
    fn each_level_is_the_min_max_of_pairs_from_the_previous_level() {
        let samples: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.37).sin()).collect();
        let peaks = Peaks::build(&samples, 48_000);

        for pair in peaks.levels().windows(2) {
            let (fine, coarse) = (&pair[0], &pair[1]);
            assert_eq!(coarse.len(), fine.len().div_ceil(2));
            assert_eq!(coarse.bucket_frames(), fine.bucket_frames() * 2);
            for (bucket, (&min, &max)) in coarse.min().iter().zip(coarse.max()).enumerate() {
                let first = bucket * 2;
                let mut expected_min = fine.min_at(first).expect("fine bucket");
                let mut expected_max = fine.max_at(first).expect("fine bucket");
                if let Some((next_min, next_max)) = fine.get(first + 1) {
                    expected_min = expected_min.min(next_min);
                    expected_max = expected_max.max(next_max);
                }
                assert_eq!((min, max), (expected_min, expected_max));
            }
        }
    }

    #[test]
    fn columns_returns_the_requested_count_and_aggregates_the_range() {
        let mut samples = vec![0.0f32; 1024];
        samples[0] = -0.5;
        samples[511] = 0.25;
        samples[512] = -0.75;
        samples[1023] = 0.5;
        let peaks = Peaks::build(&samples, 48_000);

        let columns = peaks.columns(0, 1024, 2);
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0], (-0.5, 0.25));
        assert_eq!(columns[1], (-0.75, 0.5));

        assert_eq!(peaks.columns(0, 1000, 7).len(), 7);
        assert_eq!(peaks.columns(500, 500, 3), vec![(0.0, 0.0); 3]);
        assert_eq!(peaks.columns(1000, 500, 2), vec![(0.0, 0.0); 2]);
        assert_eq!(peaks.columns(0, 1000, 0).len(), 0);
        assert_eq!(peaks.columns(2000, 3000, 2), vec![(0.0, 0.0); 2]);

        let empty = Peaks::build(&[], 48_000);
        assert_eq!(empty.columns(0, 0, 4), vec![(0.0, 0.0); 4]);
    }

    #[test]
    fn level_for_span_picks_the_largest_bucket_that_fits_one_column() {
        let peaks = Peaks::build(&vec![0.0f32; 100_000], 48_000);

        assert_eq!(
            peaks.level_for_span(100.0).expect("base").bucket_frames(),
            256
        );
        assert_eq!(
            peaks.level_for_span(300.0).expect("base").bucket_frames(),
            256
        );
        assert_eq!(
            peaks
                .level_for_span(600.0)
                .expect("level 1")
                .bucket_frames(),
            512
        );
        assert_eq!(
            peaks
                .level_for_span(1024.0)
                .expect("level 2")
                .bucket_frames(),
            1024
        );
        assert_eq!(
            peaks
                .level_for_span(f32::INFINITY)
                .expect("coarsest")
                .bucket_frames(),
            peaks.levels().last().expect("coarsest").bucket_frames()
        );
        assert_eq!(
            peaks
                .level_for_span(f32::NAN)
                .expect("base")
                .bucket_frames(),
            256
        );

        let empty = Peaks::build(&[], 48_000);
        assert!(empty.level_for_span(100.0).is_none());
    }

    #[test]
    fn non_finite_samples_are_treated_as_silence() {
        let samples = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5];
        let peaks = Peaks::build(&samples, 48_000);
        let base = peaks.level(0).expect("base level");
        assert_eq!(base.get(0), Some((0.0, 0.5)));
    }

    #[test]
    fn duration_is_frames_over_sample_rate() {
        let samples = vec![0.0f32; 48_000];
        let peaks = Peaks::build(&samples, 48_000);
        assert!((peaks.duration_secs() - 1.0).abs() < 1e-12);
        assert_eq!(Peaks::build(&[], 0).duration_secs(), 0.0);
    }

    #[test]
    fn timeline_inverts_time_to_x_across_the_whole_timeline() {
        let timeline = Timeline::new(10.0, 800.0);

        assert_eq!(timeline.time_to_x(0.0), 0.0);
        assert_eq!(timeline.time_to_x(10.0), 800.0);
        assert_eq!(timeline.time_to_x(-1.0), 0.0);
        assert_eq!(timeline.time_to_x(11.0), 800.0);
        assert_eq!(timeline.x_to_time(0.0), 0.0);
        assert_eq!(timeline.x_to_time(800.0), 10.0);
        assert_eq!(timeline.x_to_time(-5.0), 0.0);
        assert_eq!(timeline.x_to_time(900.0), 10.0);

        for step in 0..=20 {
            let seconds = step as f64 * 0.5;
            let round_trip = timeline.x_to_time(timeline.time_to_x(seconds));
            assert!((round_trip - seconds).abs() < 1e-9);
        }
    }

    #[test]
    fn timeline_handles_zero_width_and_zero_duration_without_panicking() {
        let zero_width = Timeline::new(10.0, 0.0);
        assert_eq!(zero_width.time_to_x(5.0), 0.0);
        assert_eq!(zero_width.x_to_time(5.0), 0.0);
        assert_eq!(zero_width.frame_at_x(5.0, 48_000), 0);

        let zero_duration = Timeline::new(0.0, 800.0);
        assert_eq!(zero_duration.time_to_x(5.0), 0.0);
        assert_eq!(zero_duration.x_to_time(5.0), 0.0);

        let negative = Timeline::new(-3.0, -1.0);
        assert_eq!(negative.duration_secs(), 0.0);
        assert_eq!(negative.width(), 0.0);
    }

    #[test]
    fn hit_testing_agrees_with_x_to_time() {
        let timeline = Timeline::new(10.0, 800.0);
        let sample_rate = 48_000u32;

        for step in 0..=800 {
            let x = step as f32;
            let hit = timeline.hit_test(x, sample_rate);
            assert_eq!(hit.seconds, timeline.x_to_time(x));
            let expected = (timeline.x_to_time(x) * sample_rate as f64).floor() as usize;
            assert_eq!(hit.frame, expected);
            assert_eq!(timeline.frame_at_x(x, sample_rate), expected);
        }

        assert_eq!(timeline.hit_test(400.0, 0).frame, 0);
    }

    #[test]
    fn live_peaks_matches_batch_base_level_regardless_of_chunking() {
        let samples: Vec<f32> = (0..1_000).map(|i| (i as f32 * 0.13).sin()).collect();
        let batch = Peaks::build(&samples, 48_000);
        let base = batch.level(0).expect("base level");

        let mut live = LivePeaks::new(48_000);
        for chunk in samples.chunks(73) {
            live.push(chunk);
        }

        assert_eq!(live.frames(), samples.len());
        assert_eq!(live.bucket_count(), base.len());
        for i in 0..base.len() {
            assert_eq!(live.bucket(i), base.get(i), "bucket {i}");
        }
    }

    #[test]
    fn live_peaks_columns_pad_future_frames_with_zero() {
        let mut live = LivePeaks::new(48_000);
        live.push(&vec![0.5_f32; 512]);

        let cols = live.columns(0, 1024, 4);
        assert_eq!(cols.len(), 4);
        assert_eq!(cols[0], (0.5, 0.5));
        assert_eq!(cols[1], (0.5, 0.5));
        assert_eq!(cols[2], (0.0, 0.0), "past head is blank");
        assert_eq!(cols[3], (0.0, 0.0));
    }

    #[test]
    fn snap_zero_crossing_finds_nearest_sign_change_and_respects_radius() {
        // Sign flips between index 10 (+0.2) and 11 (-0.2).
        let mut samples = vec![0.2_f32; 30];
        for sample in &mut samples[11..] {
            *sample = -0.2;
        }
        assert_eq!(snap_zero_crossing(&samples, 13, 5), Some(11));
        assert_eq!(snap_zero_crossing(&samples, 9, 5), Some(11));
        assert_eq!(
            snap_zero_crossing(&samples, 25, 4),
            None,
            "crossing outside max_radius returns None"
        );
        assert_eq!(snap_zero_crossing(&[], 0, 5), None);
    }

    #[test]
    fn snap_zero_crossing_interleaved_probes_channel_zero() {
        // Stereo interleaved: ch0 crosses at frame 4, ch1 stays DC.
        let mut samples = Vec::new();
        for frame in 0..10 {
            let ch0 = if frame < 4 { 0.5 } else { -0.5 };
            samples.push(ch0);
            samples.push(0.8);
        }
        assert_eq!(snap_zero_crossing_interleaved(&samples, 2, 6, 4), Some(4));
    }
}

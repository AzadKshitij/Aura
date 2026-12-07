//! Playback state over a fixed frame length (EDT-07, EDT-21, EDT-22).
//!
//! The transport knows the take's length and channel count and nothing about the
//! audio data itself. Position advances only when [`Transport::pull_from`] copies
//! samples out, so a UI playhead reading [`Transport::position_frames`] can never
//! drift ahead of what the device actually played.
//!
//! Positions are frame indices in `0..=frames`. `frames` itself is the end
//! sentinel: a finished transport sits at `frames`, one past the last frame.
//! Seeking clamps to that range, so a stereo position is always on a frame
//! boundary and never mid-frame (EDT-07).

/// Playback position and play/pause state over a take of `frames` frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transport {
    frames: usize,
    channels: u16,
    position_frames: usize,
    playing: bool,
    /// Position at the last `play()`, restored by the first `stop()` (EDT-22).
    resume_frame: Option<usize>,
    /// Optional end for this play run, used by the Cleanup audition to stop at the
    /// end of the Original or Cleaned half without ending the whole buffer.
    stop_at: Option<usize>,
    /// Optional `start..end` range played on a seamless loop (Slice 7, `L`).
    loop_range: Option<(usize, usize)>,
}

impl Transport {
    /// A paused transport at frame 0 over a take of `frames` frames.
    pub fn new(frames: usize, channels: u16) -> Self {
        Self {
            frames,
            channels,
            position_frames: 0,
            playing: false,
            resume_frame: None,
            stop_at: None,
            loop_range: None,
        }
    }

    /// Total length of the take, in frames.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Channel count of the take. A partial trailing frame in a pull request is
    /// never played.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Current position, in frames. Equal to [`Self::frames`] when finished.
    pub fn position_frames(&self) -> usize {
        self.position_frames
    }

    /// Current position in seconds, or `0.0` for a zero sample rate.
    pub fn position_secs(&self, sample_rate: u32) -> f64 {
        if sample_rate == 0 {
            0.0
        } else {
            self.position_frames as f64 / f64::from(sample_rate)
        }
    }

    /// Frames left from the current position to the end.
    pub fn remaining_frames(&self) -> usize {
        self.frames.saturating_sub(self.position_frames)
    }

    /// Whether playback is running.
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Whether the position has reached the end of the take.
    ///
    /// True for a zero-length take at any time, and true after a pull crosses
    /// the end (which also clears [`Self::is_playing`]).
    pub fn is_finished(&self) -> bool {
        self.position_frames >= self.frames
    }

    /// Start playback from the current position (EDT-21).
    ///
    /// Playing from the end restarts at frame 0, the natural "play again" for a
    /// finished take. A zero-length take never starts. The position is recorded
    /// as the point the first [`Self::stop`] returns to (EDT-22); calling `play`
    /// again while playing moves that point to the current position.
    pub fn play(&mut self) {
        if self.is_finished() {
            self.position_frames = 0;
        }
        self.playing = !self.is_finished();
        if self.playing {
            self.resume_frame = Some(self.position_frames);
        }
    }

    /// Pause playback, keeping the position.
    pub fn pause(&mut self) {
        self.playing = false;
    }

    /// Toggle play/pause (Space, EDT-21).
    pub fn toggle(&mut self) {
        if self.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Stop (EDT-22): the first stop pauses and returns to where playback
    /// started; a second stop goes to frame 0.
    ///
    /// Stopping when paused, or before playback ever started, goes to frame 0
    /// (there is no playback start to return to). Seeking does not move the
    /// remembered start, so stop after a seek-during-playback still returns to
    /// the original play point.
    pub fn stop(&mut self) {
        self.playing = false;
        let target = self.resume_frame.take().unwrap_or(0);
        self.position_frames = target.min(self.frames);
    }

    /// Seek to `frame`, clamped to `0..=frames`. Keeps the play state.
    pub fn seek_frames(&mut self, frame: usize) {
        self.position_frames = frame.min(self.frames);
    }

    /// Limit this play run to stop at `frame`, or clear the limit with `None`.
    ///
    /// The take keeps its full length; only [`Self::pull_from`] honours the stop,
    /// pausing when the position reaches it. The Cleanup audition uses it to play
    /// the Original or Cleaned half of one buffer without bleeding into the next.
    pub fn set_stop_at(&mut self, frame: Option<usize>) {
        self.stop_at = frame.map(|frame| frame.min(self.frames));
    }

    /// Loop playback continuously between `start..end` (clamped to `0..=frames`).
    ///
    /// Pass `None`, or a range that is empty once clamped, to disable looping. The
    /// wrap happens inside [`Self::pull_from`], so it is sample-accurate and
    /// gapless (Slice 7, `L`).
    pub fn set_loop_range(&mut self, range: Option<(usize, usize)>) {
        self.loop_range = range.and_then(|(start, end)| {
            let start = start.min(self.frames);
            let end = end.min(self.frames);
            (end > start).then_some((start, end))
        });
    }

    /// The loop range in effect, if any (Slice 7).
    pub fn loop_range(&self) -> Option<(usize, usize)> {
        self.loop_range
    }

    /// Seek to `secs`, clamped to the take. Keeps the play state.
    ///
    /// Seconds are rounded to the nearest frame, so a stereo seek always lands
    /// on a frame boundary. A negative, NaN or non-finite input clamps to the
    /// start (or the end, for positive infinity).
    pub fn seek_secs(&mut self, secs: f64, sample_rate: u32) {
        let frame = if secs.is_nan() {
            0
        } else {
            let scaled = secs.max(0.0) * f64::from(sample_rate);
            // Saturating float-to-int cast: +inf and huge values become
            // `usize::MAX` and are clamped right after.
            scaled.round() as usize
        };
        self.seek_frames(frame);
    }

    /// Fill `out` with interleaved samples from `samples` (the take, same
    /// channel layout), advance the position, and return the number of samples
    /// written.
    ///
    /// - While paused, nothing is written: `out` is zero-filled and `0` is
    ///   returned. Callers that need the samples anyway use a seek or play.
    /// - Only whole frames are copied. If `out.len()` is not a multiple of the
    ///   channel count, the trailing partial frame is zero-filled and not
    ///   counted, so a stereo position never lands mid-frame.
    /// - Past the end, the remainder of `out` is zero-filled and playback stops.
    /// - With a loop range set ([`Self::set_loop_range`]) the copy wraps back to the
    ///   range's start instead of stopping, so a selection loops gaplessly.
    ///
    /// Allocates nothing, so it is safe to call from a device callback.
    pub fn pull_from(&mut self, samples: &[f32], out: &mut [f32]) -> usize {
        let channels = usize::from(self.channels);
        let whole_frames = out.len() / channels.max(1);
        if !self.playing || channels == 0 || whole_frames == 0 {
            out.fill(0.0);
            return 0;
        }

        let available_frames = samples.len() / channels;
        let limit = self.stop_at.unwrap_or(self.frames).min(self.frames);
        let mut written = 0;
        while written < whole_frames * channels {
            let remaining_frames = whole_frames - written / channels;
            let mut frames_end = limit;
            if let Some((loop_start, loop_end)) = self.loop_range {
                if self.position_frames >= loop_end {
                    self.position_frames = loop_start;
                }
                // A chunk never crosses the loop's out point, even while the playhead is
                // still before the in point: the next iteration wraps it.
                frames_end = frames_end.min(loop_end);
            }
            let frames = remaining_frames
                .min(frames_end.saturating_sub(self.position_frames))
                .min(available_frames.saturating_sub(self.position_frames));
            if frames == 0 {
                // The take (or the loop's material) ran out: playback pauses, as it
                // always does at the end of a non-looping run.
                self.playing = false;
                break;
            }
            let start = self.position_frames * channels;
            let chunk = frames * channels;
            out[written..written + chunk].copy_from_slice(&samples[start..start + chunk]);
            written += chunk;
            self.position_frames += frames;
            if self.loop_range.is_none() && self.position_frames >= limit {
                self.position_frames = self.position_frames.min(self.frames);
                self.playing = false;
                break;
            }
        }
        out[written..].fill(0.0);
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn transport(frames: usize) -> Transport {
        Transport::new(frames, 1)
    }

    /// A ramp take so every position is distinguishable.
    fn ramp(frames: usize, channels: usize) -> Vec<f32> {
        (0..frames * channels).map(|i| i as f32).collect()
    }

    #[test]
    fn pull_inside_take_returns_requested_samples() {
        let samples = ramp(10, 1);
        let mut t = transport(10);
        t.play();
        let mut out = [0.0; 4];
        assert_eq!(t.pull_from(&samples, &mut out), 4);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0]);
        assert_eq!(t.position_frames(), 4);
        assert!(t.is_playing());

        let mut out = [0.0; 3];
        assert_eq!(t.pull_from(&samples, &mut out), 3);
        assert_eq!(out, [4.0, 5.0, 6.0]);
        assert_eq!(t.position_frames(), 7);
    }

    #[test]
    fn pull_across_end_returns_remaining_and_finishes() {
        let samples = ramp(5, 1);
        let mut t = transport(5);
        t.play();
        let mut out = [0.0; 8];
        assert_eq!(t.pull_from(&samples, &mut out), 5);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0, 4.0, 0.0, 0.0, 0.0]);
        assert_eq!(t.position_frames(), 5);
        assert!(t.is_finished());
        assert!(!t.is_playing());

        let mut out = [1.0; 3];
        assert_eq!(t.pull_from(&samples, &mut out), 0);
        assert_eq!(out, [0.0; 3], "a finished transport writes silence");
    }

    #[test]
    fn pause_does_not_advance_and_play_resumes() {
        let samples = ramp(8, 1);
        let mut t = transport(8);
        t.play();
        let mut out = [0.0; 2];
        assert_eq!(t.pull_from(&samples, &mut out), 2);
        assert_eq!(t.position_frames(), 2);

        t.pause();
        let mut out = [9.0; 2];
        assert_eq!(t.pull_from(&samples, &mut out), 0);
        assert_eq!(out, [0.0, 0.0]);
        assert_eq!(t.position_frames(), 2, "paused pull must not advance");

        t.play();
        let mut out = [0.0; 2];
        assert_eq!(t.pull_from(&samples, &mut out), 2);
        assert_eq!(out, [2.0, 3.0], "play resumes from the paused frame");
    }

    #[test]
    fn toggle_flips_state() {
        let mut t = transport(4);
        assert!(!t.is_playing());
        t.toggle();
        assert!(t.is_playing());
        t.toggle();
        assert!(!t.is_playing());
    }

    #[test]
    fn seek_clamps_below_zero_and_past_end() {
        let mut t = transport(10);
        t.seek_frames(100);
        assert_eq!(t.position_frames(), 10);

        t.seek_secs(-5.0, RATE);
        assert_eq!(t.position_frames(), 0);

        t.seek_secs(f64::INFINITY, RATE);
        assert_eq!(t.position_frames(), 10);
    }

    #[test]
    fn seek_secs_uses_sample_rate() {
        let mut t = transport(RATE as usize * 2);
        t.seek_secs(0.5, RATE);
        assert_eq!(t.position_frames(), 24_000);
        assert!((t.position_secs(RATE) - 0.5).abs() < 1e-9);
        assert_eq!(t.position_secs(0), 0.0);
    }

    #[test]
    fn stereo_seek_lands_on_a_frame_boundary() {
        let mut t = Transport::new(4_800, 2);
        t.seek_secs(0.000_01, RATE);
        assert_eq!(t.position_frames(), 0, "under half a frame rounds down");
        t.seek_secs(0.000_03, RATE);
        assert_eq!(t.position_frames(), 1, "over half a frame rounds up");

        t.seek_secs(0.05, RATE);
        assert_eq!(t.position_frames(), 2_400);
        let samples = ramp(4_800, 2);
        t.play();
        let mut out = [0.0; 6];
        let written = t.pull_from(&samples, &mut out);
        assert_eq!(written, 6);
        let start = 2_400 * 2;
        assert_eq!(
            out,
            [
                start as f32,
                start as f32 + 1.0,
                start as f32 + 2.0,
                start as f32 + 3.0,
                start as f32 + 4.0,
                start as f32 + 5.0,
            ]
        );
    }

    #[test]
    fn a_stop_point_pauses_at_the_boundary_and_keeps_the_take_length() {
        let mut t = Transport::new(10, 1);
        t.set_stop_at(Some(3));
        t.play();

        let mut out = [9.0; 5];
        assert_eq!(t.pull_from(&[1.0; 10], &mut out), 3);
        assert_eq!(out, [1.0, 1.0, 1.0, 0.0, 0.0]);
        assert!(!t.is_playing(), "the run stops at its boundary");
        assert_eq!(t.position_frames(), 3);
        assert!(!t.is_finished(), "the take is still ten frames long");

        t.set_stop_at(None);
        t.seek_frames(0);
        t.play();
        assert_eq!(t.pull_from(&[1.0; 10], &mut out), 5);
        assert!(
            t.is_playing(),
            "without a stop point the take keeps playing"
        );
    }

    #[test]
    fn stop_returns_to_play_start_then_to_zero() {
        let samples = ramp(6, 1);
        let mut t = transport(6);
        t.seek_frames(2);
        t.play();
        let mut out = [0.0; 2];
        t.pull_from(&samples, &mut out);
        assert_eq!(t.position_frames(), 4, "playback moved past the start");

        t.stop();
        assert_eq!(
            t.position_frames(),
            2,
            "the first stop returns to the start"
        );
        assert!(!t.is_playing());

        t.stop();
        assert_eq!(t.position_frames(), 0, "the second stop goes to zero");
    }

    #[test]
    fn one_stop_from_frame_zero_stays_at_zero() {
        let samples = ramp(6, 1);
        let mut t = transport(6);
        t.play();
        let mut out = [0.0; 3];
        t.pull_from(&samples, &mut out);
        t.stop();
        assert_eq!(t.position_frames(), 0);
        assert!(!t.is_playing());
        assert!(!t.is_finished());
    }

    #[test]
    fn stop_when_paused_or_never_played_goes_to_zero() {
        let mut t = transport(6);
        t.seek_frames(3);
        t.stop();
        assert_eq!(t.position_frames(), 0, "never played: stop means zero");

        t.play();
        t.pause();
        t.stop();
        assert_eq!(t.position_frames(), 0, "paused: stop means zero");
    }

    #[test]
    fn seek_frames_to_exactly_the_end_is_allowed() {
        let mut t = transport(10);
        t.seek_frames(10);
        assert_eq!(t.position_frames(), 10);
        assert!(t.is_finished());
        assert_eq!(t.remaining_frames(), 0);
    }

    #[test]
    fn zero_channels_never_divides_by_zero() {
        let mut t = Transport::new(4, 0);
        t.play();
        let mut out = [1.0; 4];
        assert_eq!(t.pull_from(&[], &mut out), 0);
        assert_eq!(out, [0.0; 4]);
        assert!(!t.is_finished());
    }

    #[test]
    fn empty_and_one_sample_requests_are_safe() {
        let samples = ramp(4, 2);
        let mut t = Transport::new(4, 2);
        t.play();

        let mut empty: [f32; 0] = [];
        assert_eq!(t.pull_from(&samples, &mut empty), 0);
        assert_eq!(t.position_frames(), 0);

        let mut one = [7.0];
        assert_eq!(t.pull_from(&samples, &mut one), 0);
        assert_eq!(one, [0.0], "a lone sample cannot fill a stereo frame");
        assert_eq!(t.position_frames(), 0);
    }

    #[test]
    fn zero_length_take_zero_fills_and_finishes() {
        let mut t = transport(0);
        assert!(t.is_finished());
        t.play();
        assert!(!t.is_playing(), "an empty take cannot start");
        let mut out = [1.0; 4];
        assert_eq!(t.pull_from(&[], &mut out), 0);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(t.position_frames(), 0);
        assert!(t.is_finished());
        t.seek_secs(1.0, RATE);
        assert_eq!(t.position_frames(), 0);
    }

    #[test]
    fn pull_with_partial_trailing_frame_is_safe() {
        // Stereo, 3 samples requested: one whole frame, one sample left over.
        let samples = ramp(4, 2);
        let mut t = Transport::new(4, 2);
        t.play();
        let mut out = [9.0; 3];
        assert_eq!(t.pull_from(&samples, &mut out), 2);
        assert_eq!(out, [0.0, 1.0, 0.0], "the leftover sample is zero-filled");
        assert_eq!(t.position_frames(), 1);

        // Shorter than one frame: nothing is written, position holds.
        let mut out = [9.0; 1];
        assert_eq!(t.pull_from(&samples, &mut out), 0);
        assert_eq!(out, [0.0]);
        assert_eq!(t.position_frames(), 1);
        assert!(t.is_playing());
    }

    #[test]
    fn loop_range_wraps_seamlessly_across_pulls() {
        let samples = ramp(10, 1);
        let mut t = transport(10);

        t.set_loop_range(Some((2, 5)));
        assert_eq!(t.loop_range(), Some((2, 5)));

        t.seek_frames(3);
        t.play();
        let mut out = [0.0; 4];
        assert_eq!(t.pull_from(&samples, &mut out), 4);
        assert_eq!(
            out,
            [3.0, 4.0, 2.0, 3.0],
            "the copy wraps from the out point back to the in point"
        );
        assert_eq!(t.position_frames(), 4);
        assert!(t.is_playing(), "looping never pauses at the out point");

        let mut out = [0.0; 3];
        assert_eq!(t.pull_from(&samples, &mut out), 3);
        assert_eq!(out, [4.0, 2.0, 3.0], "the next pull lands inside the loop");
        assert_eq!(t.position_frames(), 4);
        assert!(t.is_playing());
        assert!(!t.is_finished());

        // A pull that starts before the in point still stops at the out point and wraps,
        // so one callback can never play past `loop_end`.
        let mut early = transport(10);
        early.set_loop_range(Some((4, 6)));
        early.seek_frames(2);
        early.play();
        let mut out = [0.0; 8];
        assert_eq!(early.pull_from(&samples, &mut out), 8);
        assert_eq!(
            out,
            [2.0, 3.0, 4.0, 5.0, 4.0, 5.0, 4.0, 5.0],
            "frames before the in point play once, then the loop wraps at the out point"
        );
        assert_eq!(early.position_frames(), 6);
        assert!(early.is_playing());

        t.set_loop_range(Some((7, 99)));
        assert_eq!(
            t.loop_range(),
            Some((7, 10)),
            "the range clamps to the take"
        );
        assert_eq!(
            t.frames(),
            10,
            "a loop never lengthens or shortens the take"
        );

        t.set_loop_range(Some((6, 6)));
        assert_eq!(t.loop_range(), None, "an empty range disables looping");
        t.set_loop_range(Some((8, 3)));
        assert_eq!(t.loop_range(), None, "an inverted range disables looping");
        t.set_loop_range(None);
        assert_eq!(t.loop_range(), None);

        // With looping off again the take ends where it always did.
        let mut t = transport(6);
        t.set_loop_range(Some((1, 3)));
        t.set_loop_range(None);
        t.play();
        let mut out = [0.0; 8];
        assert_eq!(t.pull_from(&samples, &mut out), 6);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 0.0, 0.0]);
        assert!(t.is_finished());
        assert!(!t.is_playing());
    }

    #[test]
    fn play_from_the_end_restarts() {
        let samples = ramp(2, 1);
        let mut t = transport(2);
        t.play();
        let mut out = [0.0; 2];
        t.pull_from(&samples, &mut out);
        assert!(t.is_finished());
        t.play();
        assert!(t.is_playing());
        assert_eq!(t.position_frames(), 0);
    }
}

//! The live Cleanup audition (CLN-13, D-29).
//!
//! The Cleanup preview used to play one half of a 7 s sample and stop, and any change to the
//! draft dropped the audio, so every edit needed another press of Preview. [`LiveAudition`]
//! instead loops the chosen half until it is stopped, keeps its place when the user flips between
//! Original and Cleaned, and takes a freshly rendered buffer without stopping: the new audio is
//! crossfaded in at the playhead by [`aura_audio::Output::swap_buffer`].
//!
//! Nothing here uses Rune types; the pure helpers are unit tested without an audio device.

use std::sync::Arc;

use aura_audio::{Output, Player};
use aura_io::Wav;

/// Which half of the audition buffer is monitored (CLN-15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanupSide {
    Original,
    Cleaned,
}

/// The `start..end` frames of `side` in an audition buffer made of two `segment_frames` halves,
/// Original first (CLN-08).
pub(crate) fn side_range(side: CleanupSide, segment_frames: usize) -> (usize, usize) {
    match side {
        CleanupSide::Original => (0, segment_frames),
        CleanupSide::Cleaned => (segment_frames, segment_frames * 2),
    }
}

/// Where `position` (a frame of the audition buffer, inside `from`'s half) lands in `to`'s half:
/// the same offset into the sample, clamped inside the half. A switch therefore never restarts
/// the sample or leaves a gap (S5).
pub(crate) fn retarget_position(
    position: usize,
    from: CleanupSide,
    to: CleanupSide,
    segment_frames: usize,
) -> usize {
    let (from_start, _) = side_range(from, segment_frames);
    let (to_start, _) = side_range(to, segment_frames);
    let offset = position
        .saturating_sub(from_start)
        .min(segment_frames.saturating_sub(1));
    to_start + offset
}

/// The dedicated output that loops the audition buffer, so the main transport and playhead stay
/// untouched (CLN-08).
pub(crate) struct LiveAudition {
    output: Output,
    segment_frames: usize,
    side: CleanupSide,
    playing: bool,
}

impl LiveAudition {
    pub(crate) fn new(audition: Arc<Wav>, segment_frames: usize) -> Result<Self, String> {
        let output =
            Output::new(Player::from_buffer(audition)).map_err(|error| error.to_string())?;
        Ok(Self {
            output,
            segment_frames,
            side: CleanupSide::Cleaned,
            playing: false,
        })
    }

    pub(crate) fn set_monitor_muted(&self, muted: bool) {
        self.output.set_monitor_muted(muted);
    }

    /// Start looping `side` from its start, or keep looping from the current place when it is
    /// already playing.
    pub(crate) fn play(&mut self, side: CleanupSide) {
        if self.playing {
            self.set_side(side);
            return;
        }
        let (start, end) = side_range(side, self.segment_frames);
        self.side = side;
        self.output.set_stop_at(None);
        self.output.retarget((start, end), start);
        self.output.play();
        self.playing = true;
    }

    /// Flip the monitored half, keeping the position inside the sample. A paused audition only
    /// remembers the side.
    pub(crate) fn set_side(&mut self, side: CleanupSide) {
        if side == self.side {
            return;
        }
        if self.playing {
            let position = retarget_position(
                self.output.position_frames(),
                self.side,
                side,
                self.segment_frames,
            );
            let (start, end) = side_range(side, self.segment_frames);
            self.output.retarget((start, end), position);
        }
        self.side = side;
    }

    /// Take a freshly rendered buffer without stopping. The new audio crossfades in at the
    /// playhead; the position inside the sample and the play state are kept (D-29). If the
    /// sample length changed, the playhead is re-placed at the same offset afterwards, which is
    /// a plain jump; the sample window is fixed while the sheet is open, so this is not reached
    /// today.
    pub(crate) fn install(&mut self, buffer: Arc<Wav>, segment_frames: usize) {
        let (old_start, _) = side_range(self.side, self.segment_frames);
        let offset = self.output.position_frames().saturating_sub(old_start);
        self.output.swap_buffer(buffer);
        if segment_frames != self.segment_frames {
            self.segment_frames = segment_frames;
            let (start, end) = side_range(self.side, segment_frames);
            self.output.retarget(
                (start, end),
                start + offset.min(segment_frames.saturating_sub(1)),
            );
        }
    }

    pub(crate) fn pause(&mut self) {
        self.output.pause();
        self.output.set_loop_range(None);
        self.playing = false;
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.playing
    }

    /// Notice a device that stopped on its own; returns whether anything changed. The loop never
    /// ends by itself, so this only reports an output that went away.
    pub(crate) fn poll(&mut self) -> bool {
        if self.playing && !self.output.is_playing() {
            self.playing = false;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_ranges_are_the_two_halves() {
        assert_eq!(side_range(CleanupSide::Original, 100), (0, 100));
        assert_eq!(side_range(CleanupSide::Cleaned, 100), (100, 200));
    }

    #[test]
    fn side_switch_keeps_the_offset_into_the_sample() {
        assert_eq!(
            retarget_position(40, CleanupSide::Original, CleanupSide::Cleaned, 100),
            140
        );
        assert_eq!(
            retarget_position(140, CleanupSide::Cleaned, CleanupSide::Original, 100),
            40
        );
    }

    #[test]
    fn side_switch_is_gapless_round_trip() {
        for position in [0, 1, 57, 99] {
            let there =
                retarget_position(position, CleanupSide::Original, CleanupSide::Cleaned, 100);
            let back = retarget_position(there, CleanupSide::Cleaned, CleanupSide::Original, 100);
            assert_eq!(back, position);
        }
    }

    #[test]
    fn retarget_clamps_a_position_past_the_half() {
        assert_eq!(
            retarget_position(500, CleanupSide::Original, CleanupSide::Cleaned, 100),
            199
        );
        assert_eq!(
            retarget_position(0, CleanupSide::Cleaned, CleanupSide::Original, 100),
            0
        );
    }

    #[test]
    fn an_empty_segment_does_not_underflow() {
        assert_eq!(
            retarget_position(0, CleanupSide::Original, CleanupSide::Cleaned, 0),
            0
        );
    }
}

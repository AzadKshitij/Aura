//! Transport + preview cache behind one handle for the device callback.
//!
//! The WASAPI callback owns a [`Player`]: it asks for samples, gets them from the
//! cached render, and the transport advances by exactly what was played (EDT-21).
//! Nothing in [`Player::pull`] allocates.

use std::sync::Arc;

use aura_doc::Project;
use aura_io::Wav;

use crate::preview::Preview;
use crate::transport::Transport;

/// A short transient crossfade from the audio a swapped buffer replaced into the new audio
/// (CLN-13). It lives beside the buffer, never in it: baking the blend into the stored buffer
/// would put a discontinuity at the same frame on every later pass of a loop.
///
/// `old` holds only the replaced frames, copied when the swap was requested, so the device
/// callback reads it and never allocates or frees anything.
#[derive(Debug, Clone, Default)]
struct Fade {
    old: Vec<f32>,
    channels: usize,
    frames: usize,
    done: usize,
}

impl Fade {
    fn is_active(&self) -> bool {
        self.done < self.frames
    }

    /// Blend the old audio into `out` (just pulled, `n` samples), advancing the fade.
    fn apply(&mut self, out: &mut [f32]) {
        if !self.is_active() || self.channels == 0 {
            return;
        }
        for frame in out.chunks_exact_mut(self.channels) {
            if !self.is_active() {
                break;
            }
            let weight = (self.done + 1) as f32 / (self.frames + 1) as f32;
            let base = self.done * self.channels;
            for (channel, sample) in frame.iter_mut().enumerate() {
                *sample = self.old[base + channel] * (1.0 - weight) + *sample * weight;
            }
            self.done += 1;
        }
    }

    /// Abandon the fade, keeping its allocation.
    fn cancel(&mut self) {
        self.old.clear();
        self.frames = 0;
        self.done = 0;
    }
}

/// A transport playing from a cached render of one project.
#[derive(Debug, Clone)]
pub struct Player {
    transport: Transport,
    preview: Preview,
    /// The take-rate render the playback buffer was prepared from, before any
    /// resampling or playback-speed stretch (Slice 7). A speed change rebuilds
    /// the playback buffer from this and nothing else.
    source: Arc<Wav>,
    /// The crossfade after an audition swap, if one is still running (CLN-13).
    fade: Fade,
}

impl Player {
    /// Render `project` and build a paused player over it.
    pub fn new(project: &Project) -> Self {
        let preview = Preview::new(project);
        let source = Arc::clone(preview.wav());
        let transport = Transport::new(preview.frames(), preview.channels());
        Self {
            transport,
            preview,
            source,
            fade: Fade::default(),
        }
    }

    /// Build a paused player over an already-rendered take (D-18). The caller guarantees
    /// `rendered` is `project`'s render; nothing is rendered here.
    pub fn from_rendered(project: &Project, rendered: Arc<Wav>) -> Self {
        let mut preview = Preview::empty();
        preview.adopt(project, Arc::clone(&rendered));
        let transport = Transport::new(preview.frames(), preview.channels());
        Self {
            transport,
            preview,
            source: rendered,
            fade: Fade::default(),
        }
    }

    /// Build a paused player over a standalone buffer, for a short audition that
    /// has no project or edit list behind it. Nothing is rendered or copied.
    pub fn from_buffer(wav: Arc<Wav>) -> Self {
        let preview = Preview::from_wav(Arc::clone(&wav));
        let transport = Transport::new(preview.frames(), preview.channels());
        Self {
            transport,
            preview,
            source: wav,
            fade: Fade::default(),
        }
    }

    /// The transport, for playhead reads.
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// The transport, for play/pause/seek/stop commands.
    pub fn transport_mut(&mut self) -> &mut Transport {
        &mut self.transport
    }

    /// The cached render.
    pub fn preview(&self) -> &Preview {
        &self.preview
    }

    /// The take-rate render the playback buffer was prepared from (Slice 7).
    pub(crate) fn source_wav(&self) -> &Arc<Wav> {
        &self.source
    }

    /// Re-render if the edit list changed. Returns whether a render happened.
    ///
    /// The new transport starts paused at the old position, clamped to the new
    /// length, so a refresh never jumps the playhead or leaves it past the end.
    /// A refresh also clears the remembered play start: the next [`Transport::stop`]
    /// goes to frame 0.
    pub fn sync(&mut self, project: &Project) -> bool {
        if !self.preview.is_stale(project) {
            return false;
        }
        self.preview.refresh(project);
        self.source = Arc::clone(self.preview.wav());
        let loop_range = self.transport.loop_range();
        let position = self.transport.position_frames();
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        transport.set_loop_range(loop_range);
        self.transport = transport;
        true
    }

    /// Fill `out` from the cache, advance the transport, and return the number
    /// of samples written. Allocation-free; see [`Transport::pull_from`] for the
    /// pause, partial-frame and end-of-take rules.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        let written = self.transport.pull_from(self.preview.samples(), out);
        self.fade.apply(&mut out[..written]);
        written
    }

    /// Drop any running crossfade. A seek or a loop retarget moves the playhead away from the
    /// frames the fade was copied for, so it must not keep blending.
    pub(crate) fn cancel_fade(&mut self) {
        self.fade.cancel();
    }

    /// Adopt an already-rendered take without rendering (D-18). The new transport starts
    /// paused at the old position, clamped to the new length, and the remembered stop point
    /// is cleared, exactly as [`Player::sync`] does after its refresh. Returns whether the
    /// adopted audio differs from the current cache (a different `Arc` or different edits).
    pub fn adopt(&mut self, project: &Project, rendered: Arc<Wav>) -> bool {
        if self.preview.matches_source_arc(&rendered) && !self.preview.is_stale(project) {
            return false;
        }
        self.preview.adopt(project, Arc::clone(&rendered));
        self.source = rendered;
        let loop_range = self.transport.loop_range();
        let position = self.transport.position_frames();
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        transport.set_loop_range(loop_range);
        self.transport = transport;
        true
    }

    /// Replace the cached buffer with a device-rate resampled buffer, scaling the
    /// current transport position and loop range from `from_rate` to `to_rate`.
    pub(crate) fn install_resampled(
        &mut self,
        playback_wav: Arc<Wav>,
        from_rate: u32,
        to_rate: u32,
    ) {
        let old_pos = self.transport.position_frames();
        let scaled_pos = scale_position(old_pos, from_rate, to_rate);
        let loop_range = self.transport.loop_range().map(|(start, end)| {
            (
                scale_position(start, from_rate, to_rate),
                scale_position(end, from_rate, to_rate),
            )
        });
        self.preview.replace_playback_wav(playback_wav);
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(scaled_pos);
        transport.set_loop_range(loop_range);
        self.transport = transport;
    }

    /// Replace the cached playback buffer (already at the device rate) and put the
    /// transport at `position`, restoring the play state and loop range. Used by a
    /// playback-speed change, which rebuilds the buffer off the UI thread (Slice 7).
    pub(crate) fn replace_playback(
        &mut self,
        playback_wav: Arc<Wav>,
        position: usize,
        playing: bool,
        loop_range: Option<(usize, usize)>,
    ) {
        self.preview.replace_playback_wav(playback_wav);
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        transport.set_loop_range(loop_range);
        if playing {
            transport.play();
        }
        self.transport = transport;
    }

    /// Swap the playing audition buffer for `next` (already at the playback rate) without
    /// stopping (CLN-13, D-29), and return the buffer it replaced so the caller can free it
    /// outside the player lock.
    ///
    /// The play state, the position and the loop range are kept. When `next` has the same
    /// channel layout as the buffer it replaces, the next `crossfade_frames` frames from the
    /// current position (stopping at the loop end, so the blend never straddles a wrap) are
    /// blended from the old audio into the new by [`Player::pull`]. Only that short stretch of
    /// old audio is copied here, so the lock is held for a few hundred samples, not a buffer.
    pub(crate) fn swap_audition(&mut self, next: Arc<Wav>, crossfade_frames: usize) -> Arc<Wav> {
        let position = self.transport.position_frames();
        let playing = self.transport.is_playing();
        let loop_range = self.transport.loop_range();
        let channels = usize::from(next.channels).max(1);

        self.fade.cancel();
        if next.channels == self.preview.channels() && crossfade_frames > 0 {
            let old = self.preview.samples();
            let old_frames = old.len() / channels;
            let run_end = match loop_range {
                Some((start, end)) if position >= start && position < end => end,
                _ => old_frames,
            };
            let end_frame = run_end.min(old_frames).min(next.frames());
            let span = end_frame.saturating_sub(position).min(crossfade_frames);
            if span > 0 {
                self.fade
                    .old
                    .extend_from_slice(&old[position * channels..(position + span) * channels]);
                self.fade.channels = channels;
                self.fade.frames = span;
                self.fade.done = 0;
            }
        }

        let previous = self.preview.swap_playback_wav(next);
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        transport.set_loop_range(loop_range);
        if playing {
            transport.play();
        }
        self.transport = transport;
        previous
    }

    /// Adopt a playback-rate buffer rendered from `project`, preserving the device-rate
    /// transport position and loop range, clamped to the new length.
    pub(crate) fn adopt_resampled(
        &mut self,
        project: &Project,
        source: Arc<Wav>,
        playback_wav: Arc<Wav>,
    ) -> bool {
        if self
            .preview
            .source_ptr_matches(Arc::as_ptr(&source) as usize)
            && !self.preview.is_stale(project)
        {
            return false;
        }
        self.preview
            .adopt_with_source(project, Arc::as_ptr(&source) as usize, playback_wav);
        self.source = source;
        let loop_range = self.transport.loop_range();
        let position = self.transport.position_frames();
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        transport.set_loop_range(loop_range);
        self.transport = transport;
        true
    }
}

/// Convert a frame index between sample rates; unchanged when either rate is zero
/// or they match.
fn scale_position(frame: usize, from_rate: u32, to_rate: u32) -> usize {
    if from_rate == 0 || to_rate == 0 || from_rate == to_rate {
        frame
    } else {
        aura_dsp::resample::scaled_len(frame, from_rate, to_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_doc::{Edit, Range};
    use aura_io::Wav;

    fn mono(samples: &[f32]) -> Project {
        Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: samples.to_vec(),
        })
    }

    #[test]
    fn a_buffer_player_plays_its_standalone_buffer() {
        let wav = Arc::new(Wav {
            sample_rate: 8_000,
            channels: 1,
            samples: vec![0.1, 0.2, 0.3],
        });
        let mut player = Player::from_buffer(wav);
        assert!(
            !player.transport().is_playing(),
            "a buffer player starts paused"
        );
        player.transport_mut().play();

        let mut out = [0.0; 2];
        assert_eq!(player.pull(&mut out), 2);
        assert_eq!(out, [0.1, 0.2]);
        assert_eq!(player.transport().position_frames(), 2);
    }

    fn constant(value: f32, frames: usize) -> Arc<Wav> {
        Arc::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![value; frames],
        })
    }

    fn pull_frames(player: &mut Player, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames];
        let written = player.pull(&mut out);
        out.truncate(written);
        out
    }

    fn largest_step(samples: &[f32]) -> f32 {
        samples
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f32, f32::max)
    }

    #[test]
    fn swap_keeps_position_play_state_and_loop() {
        let mut player = Player::from_buffer(constant(0.5, 1_000));
        player.transport_mut().set_loop_range(Some((100, 900)));
        player.transport_mut().seek_frames(300);
        player.transport_mut().play();

        player.swap_audition(constant(-0.5, 1_000), 48);

        assert_eq!(player.transport().position_frames(), 300);
        assert!(player.transport().is_playing());
        assert_eq!(player.transport().loop_range(), Some((100, 900)));
    }

    #[test]
    fn swap_crossfade_has_no_click_on_the_first_pass() {
        let mut player = Player::from_buffer(constant(0.5, 2_000));
        player.transport_mut().play();
        let mut heard = pull_frames(&mut player, 500);
        player.swap_audition(constant(-0.5, 2_000), 384);
        heard.extend(pull_frames(&mut player, 1_000));

        // A hard swap would step by 1.0 at the swap; the 384-frame blend spreads it.
        assert!(largest_step(&heard) < 0.01, "step {}", largest_step(&heard));
        assert_eq!(
            *heard.last().expect("audio"),
            -0.5,
            "ends on pure new audio"
        );
    }

    #[test]
    fn swap_crossfade_does_not_leave_a_click_in_later_loop_passes() {
        // The blend is transient, so wrapping back over the swap point on the next pass plays
        // the new audio only: no jump at the loop wrap.
        let mut player = Player::from_buffer(constant(0.5, 1_000));
        player.transport_mut().set_loop_range(Some((0, 1_000)));
        player.transport_mut().play();
        let mut heard = pull_frames(&mut player, 300);
        player.swap_audition(constant(-0.5, 1_000), 128);
        heard.extend(pull_frames(&mut player, 3_000));

        assert!(largest_step(&heard) < 0.02, "step {}", largest_step(&heard));
        let tail = &heard[heard.len() - 1_500..];
        assert!(
            tail.iter().all(|s| *s == -0.5),
            "later passes are pure new audio"
        );
    }

    #[test]
    fn swap_crossfade_stops_at_the_loop_end() {
        // The loop ends 40 frames after the playhead, inside the 384-frame fade window.
        let mut player = Player::from_buffer(constant(0.5, 1_000));
        player.transport_mut().set_loop_range(Some((100, 340)));
        player.transport_mut().seek_frames(300);
        player.transport_mut().play();
        player.swap_audition(constant(-0.5, 1_000), 384);

        let heard = pull_frames(&mut player, 200);
        // Frames 300..340 are the fade; after the wrap to 100 it is pure new audio.
        assert!(heard[40..].iter().all(|s| *s == -0.5));
        assert_eq!(player.transport().position_frames(), 100 + 160);
    }

    #[test]
    fn swap_without_crossfade_is_a_plain_replace() {
        let mut player = Player::from_buffer(constant(0.5, 100));
        player.swap_audition(constant(-0.5, 100), 0);
        assert!(player.preview().samples().iter().all(|s| *s == -0.5));
    }

    #[test]
    fn swap_to_a_different_length_clamps_the_position() {
        let mut player = Player::from_buffer(constant(0.5, 1_000));
        player.transport_mut().seek_frames(900);
        player.swap_audition(constant(-0.5, 400), 48);
        assert!(player.transport().position_frames() <= 400);
        assert_eq!(player.preview().frames(), 400);
    }

    #[test]
    fn swap_to_a_different_channel_count_does_not_blend() {
        let mut player = Player::from_buffer(constant(0.5, 1_000));
        player.transport_mut().play();
        let stereo = Arc::new(Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: vec![-0.5; 2_000],
        });
        player.swap_audition(stereo, 64);
        let mut out = vec![0.0; 8];
        assert_eq!(player.pull(&mut out), 8);
        assert!(out.iter().all(|s| *s == -0.5), "no blend across layouts");
    }

    #[test]
    fn swap_returns_the_replaced_buffer() {
        let mut player = Player::from_buffer(constant(0.5, 100));
        let old = player.swap_audition(constant(-0.5, 100), 8);
        assert!(old.samples.iter().all(|s| *s == 0.5));
    }

    #[test]
    fn a_seek_cancels_the_running_crossfade() {
        let mut player = Player::from_buffer(constant(0.5, 1_000));
        player.transport_mut().play();
        player.swap_audition(constant(-0.5, 1_000), 256);
        player.cancel_fade();
        let out = pull_frames(&mut player, 64);
        assert!(out.iter().all(|s| *s == -0.5));
    }

    #[test]
    fn pull_matches_preview_samples() {
        let project = mono(&[0.1, 0.2, 0.3, 0.4, 0.5]);
        let mut player = Player::new(&project);
        player.transport_mut().play();

        let mut out = [0.0; 3];
        assert_eq!(player.pull(&mut out), 3);
        assert_eq!(out, [0.1, 0.2, 0.3]);
        assert_eq!(&out[..], &player.preview().samples()[..3]);
    }

    #[test]
    fn pull_to_the_end_finishes_and_zero_fills() {
        let project = mono(&[1.0, 2.0]);
        let mut player = Player::new(&project);
        player.transport_mut().play();

        let mut out = [0.0; 4];
        assert_eq!(player.pull(&mut out), 2);
        assert_eq!(out, [1.0, 2.0, 0.0, 0.0]);
        assert!(player.transport().is_finished());
        assert!(!player.transport().is_playing());
    }

    #[test]
    fn paused_player_pull_is_silent_and_holds_position() {
        let project = mono(&[0.1, 0.2]);
        let mut player = Player::new(&project);
        assert!(!player.transport().is_playing());

        let mut out = [9.0; 2];
        assert_eq!(player.pull(&mut out), 0);
        assert_eq!(out, [0.0, 0.0]);
        assert_eq!(player.transport().position_frames(), 0);
    }

    #[test]
    fn sync_refreshes_after_an_edit() {
        let mut project = mono(&[0.25, 0.25]);
        let mut player = Player::new(&project);
        assert!(!player.sync(&project));

        project.push(Edit::Silence {
            range: Range::new(0, 1),
        });
        assert!(player.sync(&project));
        assert_eq!(player.preview().samples(), [0.0, 0.25]);
        assert_eq!(player.transport().frames(), 2);
        assert!(!player.transport().is_playing());
    }

    #[test]
    fn sync_keeps_position_clamped_and_paused_and_settles() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0]);
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(3);
        player.transport_mut().play();

        project.push(Edit::Delete {
            range: Range::new(0, 2),
        });
        assert!(player.sync(&project));
        assert_eq!(player.preview().frames(), 2);
        assert_eq!(
            player.transport().position_frames(),
            2,
            "the old position is clamped to the shorter take"
        );
        assert!(!player.transport().is_playing(), "a refresh pauses");
        assert!(!player.sync(&project), "a refreshed cache must settle");
    }

    #[test]
    fn sync_on_shorter_take_wipes_the_remembered_stop_point() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0]);
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(2);
        player.transport_mut().play();

        project.push(Edit::Silence {
            range: Range::new(0, 1),
        });
        assert!(player.sync(&project));
        player.transport_mut().stop();
        assert_eq!(player.transport().position_frames(), 0);
    }

    #[test]
    fn player_adopt_keeps_position_and_clamps_it() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0]);
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(3);
        player.transport_mut().play();

        project.push(Edit::Delete {
            range: Range::new(0, 2),
        });
        let rendered = Arc::new(project.render());
        assert!(player.adopt(&project, rendered));
        assert_eq!(
            player.preview().frames(),
            2,
            "the adopted take is installed"
        );
        assert_eq!(
            player.transport().position_frames(),
            2,
            "the old position is clamped to the shorter take"
        );
        assert!(!player.transport().is_playing(), "adopting pauses");

        let same = Arc::clone(player.preview().wav());
        assert!(
            !player.adopt(&project, same),
            "adopting the same render settles without a change"
        );
    }

    #[test]
    fn player_adopt_clears_the_stop_point() {
        let mut project = mono(&[1.0, 2.0, 3.0, 4.0]);
        let mut player = Player::new(&project);
        player.transport_mut().seek_frames(2);
        player.transport_mut().play();

        project.push(Edit::Silence {
            range: Range::new(0, 1),
        });
        let rendered = Arc::new(project.render());
        assert!(player.adopt(&project, rendered));
        player.transport_mut().stop();
        assert_eq!(player.transport().position_frames(), 0);
    }

    #[test]
    fn empty_project_pulls_silence() {
        let project = mono(&[]);
        let mut player = Player::new(&project);
        player.transport_mut().play();
        let mut out = [1.0; 4];
        assert_eq!(player.pull(&mut out), 0);
        assert_eq!(out, [0.0; 4]);
        assert!(player.transport().is_finished());
    }
}

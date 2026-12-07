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

/// A transport playing from a cached render of one project.
#[derive(Debug, Clone)]
pub struct Player {
    transport: Transport,
    preview: Preview,
}

impl Player {
    /// Render `project` and build a paused player over it.
    pub fn new(project: &Project) -> Self {
        let preview = Preview::new(project);
        let transport = Transport::new(preview.frames(), preview.channels());
        Self { transport, preview }
    }

    /// Build a paused player over an already-rendered take (D-18). The caller guarantees
    /// `rendered` is `project`'s render; nothing is rendered here.
    pub fn from_rendered(project: &Project, rendered: Arc<Wav>) -> Self {
        let mut preview = Preview::empty();
        preview.adopt(project, rendered);
        let transport = Transport::new(preview.frames(), preview.channels());
        Self { transport, preview }
    }

    /// Build a paused player over a standalone buffer, for a short audition that
    /// has no project or edit list behind it. Nothing is rendered or copied.
    pub fn from_buffer(wav: Arc<Wav>) -> Self {
        let preview = Preview::from_wav(wav);
        let transport = Transport::new(preview.frames(), preview.channels());
        Self { transport, preview }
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
        let position = self.transport.position_frames();
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        self.transport = transport;
        true
    }

    /// Fill `out` from the cache, advance the transport, and return the number
    /// of samples written. Allocation-free; see [`Transport::pull_from`] for the
    /// pause, partial-frame and end-of-take rules.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        self.transport.pull_from(self.preview.samples(), out)
    }

    /// Adopt an already-rendered take without rendering (D-18). The new transport starts
    /// paused at the old position, clamped to the new length, and the remembered stop point
    /// is cleared, exactly as [`Player::sync`] does after its refresh. Returns whether the
    /// adopted audio differs from the current cache (a different `Arc` or different edits).
    pub fn adopt(&mut self, project: &Project, rendered: Arc<Wav>) -> bool {
        if self.preview.matches_source_arc(&rendered) && !self.preview.is_stale(project) {
            return false;
        }
        self.preview.adopt(project, rendered);
        let position = self.transport.position_frames();
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        self.transport = transport;
        true
    }

    /// Replace the cached buffer with a device-rate resampled buffer, scaling the
    /// current transport position from `from_rate` to `to_rate`.
    pub(crate) fn install_resampled(
        &mut self,
        playback_wav: Arc<Wav>,
        from_rate: u32,
        to_rate: u32,
    ) {
        let old_pos = self.transport.position_frames();
        let scaled_pos = if from_rate == 0 || to_rate == 0 || from_rate == to_rate {
            old_pos
        } else {
            aura_dsp::resample::scaled_len(old_pos, from_rate, to_rate)
        };
        self.preview.replace_playback_wav(playback_wav);
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(scaled_pos);
        self.transport = transport;
    }

    /// Adopt a playback-rate buffer rendered from `project`, preserving the device-rate
    /// transport position clamped to the new length.
    pub(crate) fn adopt_resampled(
        &mut self,
        project: &Project,
        source_ptr: usize,
        playback_wav: Arc<Wav>,
    ) -> bool {
        if self.preview.source_ptr_matches(source_ptr) && !self.preview.is_stale(project) {
            return false;
        }
        self.preview
            .adopt_with_source(project, source_ptr, playback_wav);
        let position = self.transport.position_frames();
        let mut transport = Transport::new(self.preview.frames(), self.preview.channels());
        transport.seek_frames(position);
        self.transport = transport;
        true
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

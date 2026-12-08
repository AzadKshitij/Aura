//! Cached render of a project's edit list (engineering doc, Preview pipeline).
//!
//! Rendering a [`Project`] applies every edit in order, so doing it per device
//! callback or per UI frame would burn CPU for audio that did not change. A
//! [`Preview`] renders once and keeps the interleaved samples; playback streams
//! from that cache (EDT-21), so the edit list never runs per frame.
//!
//! The cache key is the edit list plus the **source** take's shape (frame count,
//! sample rate, channels). The rendered length is not part of the key: a
//! length-changing edit already shows up in the edit list, so a refreshed cache
//! stays current until the edit list or the source take changes. The source take
//! is immutable in [`Project`], so a new take with an identical shape is
//! deliberately treated as unchanged; call [`Preview::refresh`] when the take
//! itself is replaced.
//!
//! The rendered take is held behind an [`Arc`], so a caller that already rendered
//! it on a worker can hand it over with [`Preview::adopt`] without a second render
//! or a sample copy (D-18).

use std::sync::Arc;

use aura_doc::{Edit, Project};
use aura_io::Wav;

/// A rendered, interleaved snapshot of a project's current audio.
#[derive(Debug, Clone)]
pub struct Preview {
    /// The playable take (possibly resampled to the output device's rate).
    wav: Arc<Wav>,
    /// Pointer identity of the unresampled rendered `Arc<Wav>` last adopted.
    source_ptr: usize,
    /// Sample rate of the source take at refresh time; part of the cache key.
    source_rate: u32,
    /// Frame count of the source take at refresh time; part of the cache key.
    source_frames: usize,
    edits: Vec<Edit>,
}

impl Preview {
    /// Render `project` once and cache the result.
    pub fn new(project: &Project) -> Self {
        let mut preview = Self::empty();
        preview.refresh(project);
        preview
    }

    /// A cache with no audio, before the first `refresh` or `adopt`.
    pub(crate) fn empty() -> Self {
        Self {
            wav: Arc::new(Wav {
                sample_rate: 0,
                channels: 0,
                samples: Vec::new(),
            }),
            source_ptr: 0,
            source_rate: 0,
            source_frames: 0,
            edits: Vec::new(),
        }
    }

    /// A cache over an arbitrary buffer, for an audition that has no project
    /// behind it. [`Preview::is_stale`] is not meaningful for such a player, and
    /// the caller must not call [`Player::sync`](crate::Player::sync) on it.
    pub(crate) fn from_wav(wav: Arc<Wav>) -> Self {
        let source_ptr = Arc::as_ptr(&wav) as usize;
        let source_rate = wav.sample_rate;
        Self {
            wav,
            source_ptr,
            source_rate,
            source_frames: 0,
            edits: Vec::new(),
        }
    }

    /// The rendered take, for pointer-identity comparisons and resampling.
    pub(crate) fn wav(&self) -> &Arc<Wav> {
        &self.wav
    }

    /// Whether `rendered` is the same `Arc` that was most recently adopted.
    pub(crate) fn matches_source_arc(&self, rendered: &Arc<Wav>) -> bool {
        self.source_ptr == Arc::as_ptr(rendered) as usize
    }

    /// Whether `source_ptr` matches the last adopted unresampled `Arc`.
    pub(crate) fn source_ptr_matches(&self, source_ptr: usize) -> bool {
        self.source_ptr == source_ptr
    }

    /// Re-render `project`, replacing the cache.
    pub fn refresh(&mut self, project: &Project) {
        let rendered = Arc::new(project.render());
        self.adopt(project, rendered);
    }

    /// Adopt an already-rendered take without rendering or copying samples (D-18).
    ///
    /// The caller guarantees `rendered` is this exact `project`'s render; the cache
    /// key is recorded from `project`, so [`Preview::is_stale`] is `false` afterwards.
    pub fn adopt(&mut self, project: &Project, rendered: Arc<Wav>) {
        let source_ptr = Arc::as_ptr(&rendered) as usize;
        self.adopt_with_source(project, source_ptr, rendered);
    }

    /// Adopt a playback-rate buffer while recording the project's unresampled cache key.
    pub(crate) fn adopt_with_source(
        &mut self,
        project: &Project,
        source_ptr: usize,
        playback_wav: Arc<Wav>,
    ) {
        self.wav = playback_wav;
        self.source_ptr = source_ptr;
        self.source_rate = project.sample_rate();
        self.source_frames = project.source().frames();
        self.edits = project.edits().to_vec();
    }

    /// Replace the cached playback buffer (e.g. after resampling for an output device)
    /// without disturbing the project cache key.
    pub(crate) fn replace_playback_wav(&mut self, playback_wav: Arc<Wav>) {
        self.wav = playback_wav;
    }

    /// Replace the cached playback buffer and hand the old one back, so the caller can drop it
    /// (and free its memory) outside the player lock.
    pub(crate) fn swap_playback_wav(&mut self, playback_wav: Arc<Wav>) -> Arc<Wav> {
        std::mem::replace(&mut self.wav, playback_wav)
    }

    /// Whether `project` no longer matches the cache. Callers refresh on `true`.
    pub fn is_stale(&self, project: &Project) -> bool {
        project.edits() != self.edits.as_slice()
            || project.sample_rate() != self.source_rate
            || project.channels() != self.wav.channels
            || project.source().frames() != self.source_frames
    }

    /// Interleaved samples, same channel layout as the take.
    pub fn samples(&self) -> &[f32] {
        &self.wav.samples
    }

    /// Sample rate of the cached audio, in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.wav.sample_rate
    }

    /// Channel count of the cached audio.
    pub fn channels(&self) -> u16 {
        self.wav.channels
    }

    /// Cached length, in frames.
    pub fn frames(&self) -> usize {
        self.wav.frames()
    }

    /// Cached length in seconds, or `0.0` for a zero sample rate.
    pub fn duration_secs(&self) -> f64 {
        if self.wav.sample_rate == 0 {
            0.0
        } else {
            self.wav.frames() as f64 / f64::from(self.wav.sample_rate)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_doc::{Edit, Project, Range};
    use aura_io::Wav;

    fn mono(samples: &[f32]) -> Project {
        Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: samples.to_vec(),
        })
    }

    #[test]
    fn cache_matches_render() {
        let project = mono(&[0.1, -0.2, 0.3, -0.4]);
        let preview = Preview::new(&project);
        assert_eq!(preview.samples(), project.render().samples.as_slice());
        assert_eq!(preview.sample_rate(), 48_000);
        assert_eq!(preview.channels(), 1);
        assert_eq!(preview.frames(), 4);
        assert!((preview.duration_secs() - 4.0 / 48_000.0).abs() < 1e-12);
    }

    #[test]
    fn adopt_reuses_the_rendered_take_without_rendering() {
        let project = mono(&[0.1, 0.2, 0.3, 0.4]);
        let mut preview = Preview::new(&project);

        // Deliberately unlike `project.render()`: if adopt rendered, this would be lost.
        let marked = Arc::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![9.0, 9.0],
        });
        preview.adopt(&project, Arc::clone(&marked));

        assert_eq!(preview.samples(), marked.samples.as_slice());
        assert_eq!(preview.sample_rate(), 48_000);
        assert_eq!(preview.channels(), 1);
        assert_eq!(preview.frames(), 2);
        assert!(
            !preview.is_stale(&project),
            "adopting records the cache key, so no refresh is needed"
        );
    }

    #[test]
    fn staleness_tracks_the_edit_list() {
        let mut project = mono(&[0.5, 0.5, 0.5]);
        let mut preview = Preview::new(&project);
        assert!(!preview.is_stale(&project), "fresh cache is current");

        project.push(Edit::Silence {
            range: Range::new(0, 2),
        });
        assert!(preview.is_stale(&project));
        assert_eq!(
            preview.samples(),
            [0.5, 0.5, 0.5],
            "the stale cache is not recomputed until refreshed"
        );

        preview.refresh(&project);
        assert!(!preview.is_stale(&project));
        assert_eq!(preview.samples(), project.render().samples.as_slice());
        assert_eq!(preview.samples(), [0.0, 0.0, 0.5]);
    }

    #[test]
    fn undo_marks_the_cache_stale() {
        let mut project = mono(&[1.0, 1.0]);
        let mut preview = Preview::new(&project);
        project.push(Edit::Delete {
            range: Range::new(0, 1),
        });
        preview.refresh(&project);
        assert_eq!(preview.samples(), [1.0]);
        assert!(project.undo());
        assert!(preview.is_stale(&project));
    }

    #[test]
    fn redo_marks_the_cache_stale() {
        let mut project = mono(&[1.0, 2.0]);
        let mut preview = Preview::new(&project);
        project.push(Edit::Delete {
            range: Range::new(0, 1),
        });
        preview.refresh(&project);
        assert_eq!(preview.samples(), [2.0]);

        assert!(project.undo());
        preview.refresh(&project);
        assert!(!preview.is_stale(&project));
        assert_eq!(preview.samples(), [1.0, 2.0]);

        assert!(project.redo());
        assert!(preview.is_stale(&project), "redo changes the edit list");
    }

    #[test]
    fn delete_does_not_make_a_refreshed_cache_stale() {
        // A length-changing edit shortens the render; the cache key must use
        // the source length, not the rendered length (S5 review blocker).
        let mut project = mono(&[1.0, 2.0, 3.0]);
        project.push(Edit::Delete {
            range: Range::new(1, 2),
        });
        let mut preview = Preview::new(&project);
        assert_eq!(preview.frames(), 2);
        assert!(!preview.is_stale(&project));

        preview.refresh(&project);
        assert!(!preview.is_stale(&project), "refresh must settle the cache");
        assert_eq!(preview.samples(), [1.0, 3.0]);
    }

    #[test]
    fn empty_take_is_cached_honestly() {
        let project = mono(&[]);
        let preview = Preview::new(&project);
        assert!(preview.samples().is_empty());
        assert_eq!(preview.frames(), 0);
        assert_eq!(preview.duration_secs(), 0.0);
        assert!(!preview.is_stale(&project));
    }
}

//! Autosave of the edit list to `<take>.aura` (MOD-04), off the UI thread.
//!
//! # Rule
//!
//! The Edit screen calls [`Autosave::tick`] on every poll with the current edit-list version
//! ([`crate::edit::State`] monotonically bumps `take_version` after every audio change). A
//! version that differs from the last observed one starts a one second [`AUTOSAVE_DELAY_SECS`]
//! window; each later change moves the window's start, so a burst of edits produces **one**
//! save. When the window closes with no save running, a snapshot of the project is moved to a
//! worker thread, which calls [`aura_doc::Project::save`]. The UI thread never touches the disk
//! for an autosave.
//!
//! Only one save runs at a time. A change made while a save is running stays dirty and is
//! written by the next save, so the file always converges on the latest edit list.
//!
//! # Quit guarantee
//!
//! A pending save is flushed synchronously when the Edit screen is dropped: the window closes,
//! `R` starts a new recording, or a freshly loaded project replaces the screen. Flushing joins
//! any running worker first, then writes the current project with the same atomic
//! [`aura_doc::Project::save`]. The flush is best effort (a disk error is reported in the UI,
//! never a panic), but a clean quit therefore never loses the last edit.
//!
//! # Reopen rule
//!
//! On a window launch with no arguments the most recent `.aura` in the recordings folder is
//! reopened on Edit. "Most recent" is the file with the newest modification time; ties break by
//! the lexicographically greatest path, so the choice is deterministic. The project is opened
//! through [`aura_doc::Project::load`] first: a corrupt file, an unsupported version or a
//! missing/mismatched source WAV leaves the app on Record with an inline notice instead of an
//! empty editor or a panic.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use aura_doc::Project;

/// How long the edit list stays quiet before an autosave starts (MOD-04).
pub const AUTOSAVE_DELAY_SECS: f64 = 1.0;

/// How often the UI asks a running worker for its result.
const WORKER_POLL: Duration = Duration::from_millis(30);

/// The quiet state the toolbar shows for autosave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveState {
    /// Nothing to say yet: the opened project is already on disk and unchanged.
    Idle,
    /// A change is debouncing or a worker is writing it.
    Saving,
    /// The latest edit list reached disk.
    Saved,
    /// The save failed; the edit list stays dirty so `Retry` can try again.
    Failed(String),
}

/// Debounce over edit-list versions (pure, unit tested with a fake clock).
#[derive(Debug)]
pub struct Debounce {
    /// The newest version seen.
    observed: u64,
    /// When the current quiet window started, if anything needs writing.
    dirty_since: Option<f64>,
    /// Whether a save is running.
    in_flight: bool,
    /// The version last written, or `None` when the project has never been saved.
    saved: Option<u64>,
}

impl Debounce {
    /// A project that is already on disk at `version` (loaded from a `.aura`).
    pub fn new(version: u64) -> Self {
        Self {
            observed: version,
            dirty_since: None,
            in_flight: false,
            saved: Some(version),
        }
    }

    /// A project that has not been written yet (a take just opened on Edit).
    fn unsaved(version: u64) -> Self {
        Self {
            observed: version,
            dirty_since: None,
            in_flight: false,
            saved: None,
        }
    }

    /// Record the current version. Returns `true` when it is new.
    pub fn observe(&mut self, version: u64, now: f64) -> bool {
        if version == self.observed {
            return false;
        }
        self.observed = version;
        self.dirty_since = Some(now);
        true
    }

    /// Start the quiet window at `now` if nothing is running.
    pub fn mark_dirty(&mut self, now: f64) {
        if !self.in_flight {
            self.dirty_since = Some(now);
        }
    }

    /// Whether `version` still differs from the last written version.
    pub fn needs_save(&self, version: u64) -> bool {
        self.saved != Some(version)
    }

    /// Whether anything is debouncing or running.
    pub fn is_pending(&self) -> bool {
        self.dirty_since.is_some() || self.in_flight
    }

    /// Whether a worker is running.
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// When the quiet window started, if one is running.
    pub fn dirty_since(&self) -> Option<f64> {
        self.dirty_since
    }

    /// The version that should be written now, if the window closed. Marks a save in flight.
    pub fn take_due(&mut self, now: f64) -> Option<u64> {
        if self.in_flight {
            return None;
        }
        let since = self.dirty_since?;
        if now - since < AUTOSAVE_DELAY_SECS {
            return None;
        }
        self.in_flight = true;
        Some(self.observed)
    }

    /// Mark `version` written. Returns whether a newer edit is still waiting.
    pub fn finish(&mut self, version: u64) -> bool {
        self.in_flight = false;
        self.saved = Some(version);
        if self.observed == version {
            self.dirty_since = None;
            false
        } else {
            // The later edit already set its own `dirty_since` (or stays armed below).
            if self.dirty_since.is_none() {
                self.dirty_since = Some(0.0);
            }
            true
        }
    }

    /// A save failed: stop the automatic retry loop until an edit or `Retry` re-arms it.
    pub fn fail(&mut self) {
        self.in_flight = false;
        self.dirty_since = None;
    }

    /// Re-arm after a failure; the next tick writes immediately.
    pub fn retry(&mut self) {
        if !self.in_flight && self.saved != Some(self.observed) {
            self.dirty_since = Some(f64::NEG_INFINITY);
        }
    }

    /// The version last written.
    pub fn saved_version(&self) -> Option<u64> {
        self.saved
    }
}

/// A project-clone write running on a worker thread.
struct SaveWorker {
    result: Receiver<SaveOutcome>,
    handle: JoinHandle<()>,
}

struct SaveOutcome {
    version: u64,
    result: Result<(), String>,
}

/// The autosave controller for one Edit screen.
pub struct Autosave {
    target: PathBuf,
    source: PathBuf,
    debounce: Debounce,
    status: SaveState,
    worker: Option<SaveWorker>,
}

impl Autosave {
    /// An autosave for a project that is already on disk (reopened `.aura`).
    pub fn new(target: PathBuf, source: PathBuf, version: u64) -> Self {
        Self {
            target,
            source,
            debounce: Debounce::new(version),
            status: SaveState::Idle,
            worker: None,
        }
    }

    /// An autosave for a take just opened on Edit: write the initial project after the delay.
    pub fn unsaved(target: PathBuf, source: PathBuf, version: u64) -> Self {
        Self {
            target,
            source,
            debounce: Debounce::unsaved(version),
            status: SaveState::Saving,
            worker: None,
        }
    }

    /// The toolbar state.
    pub fn status(&self) -> &SaveState {
        &self.status
    }

    /// The real failure message, when the last save failed.
    pub fn error(&self) -> Option<&str> {
        match &self.status {
            SaveState::Failed(message) => Some(message),
            _ => None,
        }
    }

    /// Poll a running worker and start the next save when its quiet window closes.
    pub fn tick(&mut self, version: u64, now: f64, project: Option<&Project>) -> bool {
        let mut changed = self.collect(now);
        if self.debounce.observe(version, now) {
            self.status = SaveState::Saving;
            changed = true;
        }
        if !self.debounce.in_flight()
            && self.debounce.needs_save(version)
            && !matches!(self.status, SaveState::Failed(_))
        {
            if self.debounce.dirty_since().is_none() {
                self.debounce.mark_dirty(now);
            }
            self.status = SaveState::Saving;
        }
        if let Some(due) = self.debounce.take_due(now) {
            match project {
                Some(project) => {
                    self.spawn(due, project.clone());
                    self.status = SaveState::Saving;
                    changed = true;
                }
                None => self.debounce.fail(),
            }
        }
        changed
    }

    /// How long until the UI should poll again, while a save is pending.
    pub fn next_wake(&self, now: f64) -> Option<Duration> {
        if self.debounce.in_flight() {
            return Some(WORKER_POLL);
        }
        self.debounce
            .dirty_since()
            .map(|since| Duration::from_secs_f64((since + AUTOSAVE_DELAY_SECS - now).max(0.0)))
    }

    /// `Retry` after a failure: write the latest edit list now.
    pub fn retry(&mut self) {
        self.debounce.retry();
    }

    /// Best effort synchronous flush on quit or when leaving the take (see module docs).
    pub fn flush(&mut self, version: u64, project: Option<&Project>) {
        let needs_flush = self.debounce.in_flight()
            || self.debounce.dirty_since().is_some()
            || self.debounce.needs_save(version);
        if !needs_flush {
            return;
        }
        // An older worker must not land after this write.
        if let Some(worker) = self.worker.take() {
            let _ = worker.handle.join();
        }
        let Some(project) = project else {
            return;
        };
        match project.save(&self.target, &self.source) {
            Ok(()) => {
                self.debounce.finish(version);
                self.status = SaveState::Saved;
            }
            Err(error) => {
                self.debounce.fail();
                self.status = SaveState::Failed(error.to_string());
            }
        }
    }

    fn collect(&mut self, _now: f64) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        match worker.result.try_recv() {
            Ok(outcome) => {
                let Some(worker) = self.worker.take() else {
                    return false;
                };
                let _ = worker.handle.join();
                match outcome.result {
                    Ok(()) => {
                        let still_dirty = self.debounce.finish(outcome.version);
                        self.status = if still_dirty {
                            SaveState::Saving
                        } else {
                            SaveState::Saved
                        };
                    }
                    Err(message) => {
                        self.debounce.fail();
                        self.status = SaveState::Failed(message);
                    }
                }
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                if let Some(worker) = self.worker.take() {
                    let _ = worker.handle.join();
                }
                self.debounce.fail();
                self.status = SaveState::Failed("the autosave worker stopped".to_owned());
                true
            }
        }
    }

    fn spawn(&mut self, version: u64, project: Project) {
        let target = self.target.clone();
        let source = self.source.clone();
        let (sender, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let outcome = project
                .save(&target, &source)
                .map_err(|error| error.to_string());
            let _ = sender.send(SaveOutcome {
                version,
                result: outcome,
            });
        });
        self.worker = Some(SaveWorker { result, handle });
    }
}

/// The `.aura` path for a take: `take-0001.wav` → `take-0001.aura` (MOD-04).
pub fn project_path_for_take(take: &Path) -> PathBuf {
    take.with_extension("aura")
}

/// The newest `.aura` in `dir`, or `None` when the folder has none or cannot be read.
pub fn most_recent_project(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    newest_project(entries.filter_map(Result::ok).filter_map(|entry| {
        let path = entry.path();
        let is_project = path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("aura"));
        if !is_project || !path.is_file() {
            return None;
        }
        let modified = entry.metadata().and_then(|meta| meta.modified()).ok()?;
        Some((path, modified))
    }))
}

/// The newest candidate by modification time; ties break on the greater path.
///
/// Split from [`most_recent_project`] so the rule is unit tested with a synthetic clock.
pub fn newest_project(entries: impl IntoIterator<Item = (PathBuf, SystemTime)>) -> Option<PathBuf> {
    entries
        .into_iter()
        .max_by(|(path_a, time_a), (path_b, time_b)| {
            time_a.cmp(time_b).then_with(|| path_a.cmp(path_b))
        })
        .map(|(path, _)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_burst_of_edits_produces_one_save_of_the_latest_version() {
        let mut debounce = Debounce::new(0);
        assert!(debounce.observe(1, 0.0));
        assert!(debounce.observe(2, 0.2));
        assert!(debounce.observe(3, 0.8));
        assert_eq!(
            debounce.take_due(1.7),
            None,
            "the window restarted at 0.8 s"
        );
        assert_eq!(debounce.take_due(1.8), Some(3), "one save, latest version");
        assert!(debounce.in_flight());
        assert_eq!(debounce.take_due(5.0), None, "no second save in flight");
        assert!(!debounce.finish(3), "nothing newer is waiting");
        assert_eq!(debounce.saved_version(), Some(3));
        assert!(!debounce.is_pending());
    }

    #[test]
    fn a_change_during_a_save_is_written_by_the_next_save() {
        let mut debounce = Debounce::new(0);
        debounce.observe(1, 0.0);
        assert_eq!(debounce.take_due(1.0), Some(1));
        debounce.observe(2, 1.2);
        assert!(debounce.finish(1), "version 2 is still dirty");
        assert_eq!(debounce.take_due(2.2), Some(2));
        assert!(!debounce.finish(2));
        assert_eq!(debounce.saved_version(), Some(2));
    }

    #[test]
    fn a_failure_stops_retrying_until_an_edit_or_retry() {
        let mut debounce = Debounce::new(0);
        debounce.observe(1, 0.0);
        assert_eq!(debounce.take_due(1.0), Some(1));
        debounce.fail();
        assert!(!debounce.is_pending());
        assert_eq!(debounce.take_due(9.0), None, "no automatic retry loop");
        debounce.retry();
        assert_eq!(debounce.take_due(9.0), Some(1), "Retry writes immediately");
    }

    #[test]
    fn the_newest_project_wins_and_ties_break_by_name() {
        let older = PathBuf::from(r"C:\t\a.aura");
        let newer_a = PathBuf::from(r"C:\t\b.aura");
        let newer_b = PathBuf::from(r"C:\t\c.aura");
        let entries = vec![
            (older.clone(), at(10)),
            (newer_b.clone(), at(20)),
            (newer_a, at(20)),
        ];
        assert_eq!(newest_project(entries), Some(newer_b));
        assert_eq!(newest_project(Vec::new()), None);
    }

    #[test]
    fn only_aura_files_are_reopen_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "aura-ui-autosave-candidates-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the candidate folder");
        fs::write(dir.join("take-0001.txt"), b"not a project").expect("write the decoy");
        fs::write(dir.join("take-0001.aura"), b"not loaded here").expect("write the project");

        assert_eq!(most_recent_project(&dir), Some(dir.join("take-0001.aura")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_take_project_keeps_the_stem() {
        assert_eq!(
            project_path_for_take(Path::new(r"C:\t\take-0007.wav")),
            PathBuf::from(r"C:\t\take-0007.aura")
        );
    }

    #[test]
    fn a_failed_save_retries_through_the_retry_path() {
        use aura_doc::{Edit, Range};
        use aura_io::Wav;

        let dir =
            std::env::temp_dir().join(format!("aura-ui-autosave-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the retry folder");
        let target = dir.join("blocked.aura");
        // A directory at the target makes the atomic rename fail.
        fs::create_dir(&target).expect("block the target");
        let project = {
            let mut project = Project::new(Wav {
                sample_rate: 8_000,
                channels: 1,
                samples: vec![0.1; 800],
            });
            project.push(Edit::Normalize {
                range: Range::new(0, 100),
                target: 0.9,
            });
            project
        };
        let mut autosave = Autosave::unsaved(target.clone(), dir.join("take.wav"), 0);

        autosave.tick(1, 0.0, Some(&project));
        autosave.tick(1, 1.0, Some(&project));
        for _ in 0..200 {
            autosave.tick(1, 2.0, Some(&project));
            if matches!(autosave.status(), SaveState::Failed(_)) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            matches!(autosave.status(), SaveState::Failed(_)),
            "the blocked target fails the save"
        );

        fs::remove_dir(&target).expect("unblock the target");
        autosave.retry();
        for _ in 0..200 {
            autosave.tick(1, 2.0, Some(&project));
            if matches!(autosave.status(), SaveState::Saved) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            autosave.status(),
            &SaveState::Saved,
            "Retry writes the project"
        );
        assert!(target.is_file(), "the retried save exists");
        let _ = fs::remove_dir_all(&dir);
    }
}

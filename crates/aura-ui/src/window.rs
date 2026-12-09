//! More than one Aura window at a time (MOD-01: one take per window).
//!
//! Each window is its own process, started with `--open <file>`, so a take, its player and its
//! autosave never share state with another window. What the processes do share is the disk, so
//! a project is opened by one window at a time: [`ProjectLock`] holds an OS file lock for as long
//! as a window edits a project, and a second window that asks for the same project is told why it
//! cannot have it instead of racing the first one's autosave.

use std::collections::hash_map::DefaultHasher;
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rune::FileDialogOptions;

use crate::autosave;

/// Why a recording is not opened a second time.
pub const OPEN_ELSEWHERE: &str = "it is already open in an Aura window.";

/// The picker `Open recording…` shows: one audio take or a saved project.
pub fn open_dialog_options() -> FileDialogOptions {
    FileDialogOptions {
        title: "Open recording".to_owned(),
        ..FileDialogOptions::default()
    }
    .filter("Audio or project", &["wav", "flac", "mp3", "aura"])
}

/// Start another Aura window on `path`. The new process is detached from this one: closing this
/// window leaves it running.
pub fn spawn_window(path: &Path) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut command = Command::new(exe);
    command
        .arg("--open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS: no shared console, no shared Ctrl+C.
        command.creation_flags(0x0000_0200 | 0x0000_0008);
    }
    command.spawn().map(|_| ())
}

/// The project a window would edit if it opened `path`, when there already is one: a `.aura` is
/// its own project, and an audio file that has an adjacent project reopens it. An import with
/// no project yet becomes a new working copy, so it cannot collide with another window.
pub fn project_behind(path: &Path) -> Option<PathBuf> {
    let is_project = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("aura"));
    if is_project {
        return Some(path.to_path_buf());
    }
    let adjacent = autosave::project_path_for_take(path);
    adjacent.exists().then_some(adjacent)
}

/// Another window holds the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held;

/// An exclusive lock on one project, held while a window edits it. The OS releases it when the
/// window closes or crashes, so a stale lock cannot outlive its window.
#[derive(Debug)]
pub struct ProjectLock {
    _file: File,
}

impl ProjectLock {
    /// Take the lock for `project`. `Err(Held)` means another window holds it. Any other failure (a
    /// read-only settings folder, say) opens unlocked, because refusing to edit would be worse
    /// than the small risk the lock guards against.
    pub fn acquire(project: &Path) -> Result<Option<Self>, Held> {
        Self::acquire_in(&lock_dir(), project)
    }

    /// [`ProjectLock::acquire`] with the lock folder named, so tests do not touch settings.
    pub fn acquire_in(dir: &Path, project: &Path) -> Result<Option<Self>, Held> {
        if std::fs::create_dir_all(dir).is_err() {
            return Ok(None);
        }
        let Ok(file) = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(lock_name(project)))
        else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Err(Held),
            Err(std::fs::TryLockError::Error(_)) => Ok(None),
        }
    }

    /// Whether another window holds `project` right now.
    pub fn is_held(project: &Path) -> bool {
        Self::acquire(project).is_err()
    }
}

/// Where lock files live: beside the app's settings, so no project folder gets litter and a
/// read-only recordings folder still locks.
fn lock_dir() -> PathBuf {
    aura_ai::config::settings_dir().join("locks")
}

/// A lock file name for `project`: a hash of its absolute path, case-folded because Windows paths
/// are. The file stays on disk, empty: deleting it while another window is opening the same
/// project would let two windows hold different files for one project.
fn lock_name(project: &Path) -> String {
    let absolute = std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf());
    let mut hasher = DefaultHasher::new();
    absolute.to_string_lossy().to_lowercase().hash(&mut hasher);
    format!("{:016x}.lock", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aura-window-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_project_opens_in_one_window_at_a_time() {
        let dir = scratch("lock");
        let project = Path::new("C:\\take-0001.aura");
        let first = ProjectLock::acquire_in(&dir, project).expect("first window gets it");
        assert!(first.is_some());
        assert!(
            ProjectLock::acquire_in(&dir, project).is_err(),
            "a second window is refused while the first holds it"
        );
        let other = Path::new("C:\\take-0002.aura");
        assert!(
            ProjectLock::acquire_in(&dir, other).is_ok(),
            "a different project is free"
        );
        drop(first);
        assert!(
            ProjectLock::acquire_in(&dir, project).is_ok(),
            "closing the first window frees the project"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lock_name_ignores_case_and_differs_per_project() {
        assert_eq!(
            lock_name(Path::new("C:\\Takes\\A.aura")),
            lock_name(Path::new("c:\\takes\\a.aura"))
        );
        assert_ne!(
            lock_name(Path::new("C:\\takes\\a.aura")),
            lock_name(Path::new("C:\\takes\\b.aura"))
        );
    }

    #[test]
    fn a_project_file_is_its_own_project_and_a_bare_import_has_none() {
        let project = Path::new("C:\\takes\\a.AURA");
        assert_eq!(project_behind(project), Some(project.to_path_buf()));
        assert_eq!(
            project_behind(Path::new("C:\\nowhere\\never-recorded.wav")),
            None
        );
    }
}

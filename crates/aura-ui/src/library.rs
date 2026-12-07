//! The import library: where imported audio lives, what a drop means, and the recent projects
//! list.
//!
//! Imported files are copied into an app-owned folder ([`imports_dir`]), never edited in place,
//! and each import's `.aura` project sits beside its working WAV in that folder. This module
//! holds the pure planning helpers the Record and Edit screens build on: the drop decision
//! ([`plan_audio`]) and the recent projects list ([`recent_projects`], [`most_recent_project`]).
//! The widgets and the drop overlay come later; nothing here touches the UI.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::record;

/// The environment override for the imports folder, used by tests and automated runs.
pub const IMPORTS_DIR_ENV: &str = "AURA_IMPORTS_DIR";

/// Where imported audio is copied: `AURA_IMPORTS_DIR`, else the per-user data folder's
/// `Aura/imports` (`%APPDATA%` on Windows, `$XDG_DATA_HOME` or `~/.local/share` on Linux), else
/// the process temp folder's `Aura/imports`.
pub fn imports_dir() -> PathBuf {
    let override_dir = std::env::var_os(IMPORTS_DIR_ENV);
    let app_data = std::env::var_os("APPDATA").or_else(|| {
        std::env::var_os("XDG_DATA_HOME").or_else(|| {
            std::env::var_os("HOME").map(|home| {
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .into_os_string()
            })
        })
    });
    imports_dir_from(override_dir.as_deref(), app_data.as_deref())
}

/// The imports folder rule, split out so the precedence is unit tested without environment
/// variables. An override is used verbatim, even when it is relative.
pub fn imports_dir_from(override_dir: Option<&OsStr>, app_data: Option<&OsStr>) -> PathBuf {
    if let Some(dir) = override_dir.filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(app_data) = app_data.filter(|dir| !dir.is_empty()) {
        return PathBuf::from(app_data).join("Aura").join("imports");
    }
    std::env::temp_dir().join("Aura").join("imports")
}

/// What dropping a set of paths should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropPlan {
    /// Open this one file: an audio take to import, or a saved `.aura` project.
    Open(PathBuf),
    /// Refuse the drop, with the reason shown to the person.
    Reject(&'static str),
}

/// Decide what a drop of `paths` means: exactly one supported file opens, anything else is
/// refused with a reason worth reading.
pub fn plan_audio(paths: &[PathBuf]) -> DropPlan {
    let path = match paths {
        [] => return DropPlan::Reject("Drop a WAV, FLAC or MP3 file, or a .aura project."),
        [path] => path,
        _ => return DropPlan::Reject("Drop one file at a time."),
    };
    if path.is_dir() {
        return DropPlan::Reject("That's a folder. Drop an audio file.");
    }
    if is_project(path) || aura_io::is_supported_audio(path) {
        DropPlan::Open(path.clone())
    } else {
        DropPlan::Reject("Aura opens WAV, FLAC, MP3 and .aura projects.")
    }
}

/// One row of the recent projects list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentEntry {
    /// The saved `.aura` project to reopen.
    pub project_file: PathBuf,
    /// What the row shows: the original imported file's name, or the take's stem.
    pub name: String,
    /// The original imported file, when the project records one.
    pub origin: Option<PathBuf>,
}

/// The newest projects across the recordings and imports folders, newest first.
pub fn recent_projects(limit: usize) -> Vec<RecentEntry> {
    let recordings = record::recordings_dir();
    let imports = imports_dir();
    recent_projects_in(&[recordings.as_path(), imports.as_path()], limit)
}

/// The newest projects across `dirs`, newest modification time first (ties on the greater
/// path), at most `limit`. A folder that cannot be read is skipped, never a panic.
///
/// Split from [`recent_projects`] so the rule is tested with real folders.
pub fn recent_projects_in(dirs: &[&Path], limit: usize) -> Vec<RecentEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let mut found: Vec<(PathBuf, SystemTime)> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if !is_project(&path) || !path.is_file() {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
                continue;
            };
            found.push((path, modified));
        }
    }
    found.sort_by(|(path_a, time_a), (path_b, time_b)| {
        time_b.cmp(time_a).then_with(|| path_b.cmp(path_a))
    });
    found.truncate(limit);
    found.into_iter().map(|(path, _)| entry_for(path)).collect()
}

/// The newest project file, or `None` when neither folder has one.
pub fn most_recent_project() -> Option<PathBuf> {
    recent_projects(1)
        .into_iter()
        .next()
        .map(|entry| entry.project_file)
}

/// A `.aura` project file by extension, case-insensitive.
fn is_project(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("aura"))
}

/// Build the display row for one project file. The origin is read from the file directly, so a
/// damaged project still lists under its stem rather than disappearing.
fn entry_for(project_file: PathBuf) -> RecentEntry {
    let origin = aura_doc::read_origin(&project_file).ok().flatten();
    let name = origin.as_deref().and_then(Path::file_name).map_or_else(
        || project_stem(&project_file),
        |name| name.to_string_lossy().into_owned(),
    );
    RecentEntry {
        project_file,
        name,
        origin,
    }
}

/// The project file's stem with `.aura` stripped, or its full display when it has none.
fn project_stem(project_file: &Path) -> String {
    project_file.file_stem().map_or_else(
        || project_file.display().to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> PathBuf {
        PathBuf::from(value)
    }

    fn test_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aura-ui-library-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        dir
    }

    #[test]
    fn a_drop_of_nothing_is_refused_with_what_to_drop() {
        assert_eq!(
            plan_audio(&[]),
            DropPlan::Reject("Drop a WAV, FLAC or MP3 file, or a .aura project.")
        );
    }

    #[test]
    fn one_supported_file_opens() {
        assert_eq!(
            plan_audio(&[path("voice.wav")]),
            DropPlan::Open(path("voice.wav"))
        );
        assert_eq!(
            plan_audio(&[path(r"C:\takes\voice.FLAC")]),
            DropPlan::Open(path(r"C:\takes\voice.FLAC"))
        );
    }

    #[test]
    fn one_project_opens() {
        assert_eq!(
            plan_audio(&[path(r"C:\takes\take-0001.aura")]),
            DropPlan::Open(path(r"C:\takes\take-0001.aura"))
        );
    }

    #[test]
    fn two_files_are_refused_one_at_a_time() {
        assert_eq!(
            plan_audio(&[path("a.wav"), path("b.wav")]),
            DropPlan::Reject("Drop one file at a time.")
        );
    }

    #[test]
    fn a_folder_is_refused_as_a_folder() {
        let dir = test_dir("folder");
        assert_eq!(
            plan_audio(std::slice::from_ref(&dir)),
            DropPlan::Reject("That's a folder. Drop an audio file.")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsupported_file_is_refused_with_the_formats() {
        assert_eq!(
            plan_audio(&[path("notes.txt")]),
            DropPlan::Reject("Aura opens WAV, FLAC, MP3 and .aura projects.")
        );
    }

    #[test]
    fn the_imports_folder_prefers_the_override_then_app_data_then_temp() {
        let app_data = OsStr::new(r"C:\Users\ada\AppData\Roaming");
        assert_eq!(
            imports_dir_from(Some(OsStr::new(r"D:\Aura Imports")), Some(app_data)),
            path(r"D:\Aura Imports"),
            "the override beats APPDATA"
        );
        assert_eq!(
            imports_dir_from(None, Some(app_data)),
            path(r"C:\Users\ada\AppData\Roaming")
                .join("Aura")
                .join("imports"),
            "APPDATA beats the temp folder"
        );
        assert_eq!(
            imports_dir_from(None, None),
            std::env::temp_dir().join("Aura").join("imports"),
            "with neither, the temp folder holds imports"
        );
    }

    #[test]
    fn a_relative_override_is_used_verbatim() {
        assert_eq!(
            imports_dir_from(
                Some(OsStr::new("relative/imports")),
                Some(OsStr::new(r"C:\Users\ada\AppData\Roaming"))
            ),
            path("relative/imports")
        );
    }

    #[test]
    fn recent_projects_are_newest_first_and_limited() {
        use aura_doc::Project;
        use aura_io::Wav;

        let dir = test_dir("recent-order");
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.0; 48],
        };
        let older = dir.join("older.aura");
        let newer = dir.join("newer.aura");
        Project::new(wav.clone())
            .save(&older, &dir.join("older.wav"))
            .expect("save the older project");
        std::thread::sleep(std::time::Duration::from_millis(20));
        Project::new(wav)
            .save(&newer, &dir.join("newer.wav"))
            .expect("save the newer project");

        let all = recent_projects_in(&[dir.as_path()], 10);
        assert_eq!(
            all.iter()
                .map(|entry| &entry.project_file)
                .collect::<Vec<_>>(),
            vec![&newer, &older],
            "the newest project is first"
        );
        assert_eq!(
            all[0].name, "newer",
            "a project without an origin uses its stem"
        );
        assert_eq!(all[0].origin, None);

        let one = recent_projects_in(&[dir.as_path()], 1);
        assert_eq!(one.len(), 1, "the limit is respected");
        assert_eq!(one[0].project_file, newer);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_projects_name_an_import_by_its_origin_file() {
        use aura_doc::Project;
        use aura_io::Wav;

        let dir = test_dir("recent-origin");
        let origin = dir.join("Voice Memo.flac");
        let project_file = dir.join("Voice Memo.aura");
        let working = dir.join("Voice Memo.wav");
        Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.0; 48],
        })
        .with_origin(origin.clone())
        .save(&project_file, &working)
        .expect("save the import's project");

        let entries = recent_projects_in(&[dir.as_path()], 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Voice Memo.flac");
        assert_eq!(entries[0].origin, Some(origin));
        assert_eq!(entries[0].project_file, project_file);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_folder_is_skipped() {
        use aura_doc::Project;
        use aura_io::Wav;

        let dir = test_dir("recent-missing");
        let project_file = dir.join("take-0001.aura");
        Project::new(Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.0; 48],
        })
        .save(&project_file, &dir.join("take-0001.wav"))
        .expect("save the project");
        let missing = dir.join("does-not-exist");

        let entries = recent_projects_in(&[missing.as_path(), dir.as_path()], 10);
        assert_eq!(entries.len(), 1, "the readable folder still lists");
        assert_eq!(entries[0].project_file, project_file);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! The app shell: which screen owns the window, and the switches between them.
//!
//! Record is the default. A take that finishes saving moves to the Edit screen, and a take
//! opened with `--open <path.wav>` starts there directly (used for snapshots and tests). The
//! shell owns nothing about audio or drawing itself; it forwards to the screen's state.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rune::{Cx, El, KeyEvent, Tx};

use crate::autosave;
use crate::edit;
use crate::record;
use crate::theme::initial_dark;

/// How often the UI wakes while a take is opening on a worker, so the page repaints and the result
/// is picked up promptly (D-18). Inside the 16–50 ms the objective allows.
const OPENING_POLL_INTERVAL: Duration = Duration::from_millis(16);

/// Which screen is showing.
enum Screen {
    Record(Box<record::State>),
    Edit(Box<edit::State>),
    /// A take or project is being read and rendered on a worker (D-18); the window paints at once.
    Opening(Box<edit::Opening>),
}

/// State for the whole window.
pub struct State {
    /// The `--theme dark|light` choice, or `None` to follow the system.
    dark: Option<bool>,
    screen: Screen,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        let dark = initial_dark();
        let args = rune::extra_args();
        let headless = rune::is_headless();
        let screen = if let Some(path) = open_path(args) {
            Screen::Opening(Box::new(edit::Opening::begin(&path, headless)))
        } else if let Some(path) = open_project_path(args) {
            // `--open-project` is explicit: a bad file still falls back with a notice, now when the
            // opening worker reports its `Err` (D-18).
            Screen::Opening(Box::new(edit::Opening::begin_project(&path, headless)))
        } else if headless {
            // Snapshot runs never pick up a person's last project.
            Screen::Record(Box::default())
        } else {
            // MOD-04: reopen the most recent autosave instead of an empty Record screen.
            match reopen_most_recent(&record::recordings_dir(), headless) {
                Some(opening) => Screen::Opening(Box::new(opening)),
                None => Screen::Record(Box::default()),
            }
        };
        Self { dark, screen }
    }

    /// Show the Edit screen over the take just saved: read and render it on an `Opening` worker so
    /// the window never blocks (D-18).
    fn open_edit(&mut self, path: &Path) {
        self.screen = Screen::Opening(Box::new(edit::Opening::begin(path, rune::is_headless())));
    }

    /// Leave the take and start a fresh Record screen (the input reopens there).
    fn show_record(&mut self) {
        self.screen = Screen::Record(Box::default());
    }

    /// Turn a finished opening into Edit, or Record with the real notice when a project cannot be
    /// read (MOD-04). Shared by [`poll`] and the snapshot settle, so both take the one code path.
    fn install_opened(&mut self, result: Option<Result<edit::State, String>>) -> bool {
        match result {
            Some(Ok(state)) => {
                self.screen = Screen::Edit(Box::new(state));
                true
            }
            Some(Err(message)) => {
                self.screen = fallback_record(message);
                true
            }
            None => false,
        }
    }

    /// Block until any opening worker settles, so a `--scene` hook always applies to Edit (and a
    /// failed open lands on Record first). Tests and snapshot hooks only (D-18).
    fn settle_open(&mut self) {
        let result = if let Screen::Opening(opening) = &mut self.screen {
            opening.settle()
        } else {
            None
        };
        self.install_opened(result);
    }

    /// A `--scene selection` hook: show a take with a visible selection (snapshots).
    pub fn scene_selection(&mut self) {
        self.settle_open();
        if let Screen::Edit(edit) = &mut self.screen {
            edit.set_scene_selection();
        }
    }

    /// A `--scene trim` hook: select, trim, and keep the undo toast for a snapshot.
    pub fn scene_trim(&mut self) {
        self.settle_open();
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_trim();
        }
    }

    /// A `--scene cleanup` hook: open the Cleanup sheet with a pass on for a snapshot.
    pub fn scene_cleanup(&mut self) {
        self.settle_open();
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_cleanup();
        }
    }

    /// A `--scene export` hook: open the Export sheet on its idle form for a snapshot.
    pub fn scene_export(&mut self) {
        self.settle_open();
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_export();
        }
    }

    /// A `--scene shortcuts` hook: open the `?` keyboard map for a snapshot.
    pub fn scene_shortcuts(&mut self) {
        self.settle_open();
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_shortcuts();
        }
    }

    /// A `--scene menu` hook: open the `···` overflow over a selection for a snapshot.
    pub fn scene_menu(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_menu();
        }
    }

    /// A `--scene fade` hook: open the Fade button's menu over a selection for a snapshot.
    pub fn scene_fade(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_fade();
        }
    }

    /// A `--scene icons-zoomed` hook: the 4× fade-icon proof card for a snapshot.
    pub fn scene_icons_zoomed(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_icons_zoomed();
        }
    }

    /// A `--scene record` hook: show the Record screen (icons snapshot) even when a take was
    /// opened on the command line.
    pub fn scene_record(&mut self) {
        self.settle_open();
        self.show_record();
    }
}

impl record::Host for State {
    fn record_state(&self) -> Option<&record::State> {
        match &self.screen {
            Screen::Record(state) => Some(state),
            Screen::Edit(_) | Screen::Opening(_) => None,
        }
    }

    fn record_state_mut(&mut self) -> Option<&mut record::State> {
        match &mut self.screen {
            Screen::Record(state) => Some(state),
            Screen::Edit(_) | Screen::Opening(_) => None,
        }
    }
}

impl edit::Host for State {
    fn edit_state(&self) -> Option<&edit::State> {
        match &self.screen {
            Screen::Edit(state) => Some(state),
            Screen::Record(_) | Screen::Opening(_) => None,
        }
    }

    fn edit_state_mut(&mut self) -> Option<&mut edit::State> {
        match &mut self.screen {
            Screen::Edit(state) => Some(state),
            Screen::Record(_) | Screen::Opening(_) => None,
        }
    }

    fn leave_edit(&mut self) {
        self.show_record();
    }
}

/// Poll the active screen, then follow a take that just finished saving onto Edit.
pub fn poll(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    // An opening take renders on a worker (D-18): keep painting and wake again until it lands.
    let pending = match &mut state.screen {
        Screen::Opening(opening) => Some(opening.poll()),
        _ => None,
    };
    if let Some(result) = pending {
        if state.install_opened(result) {
            return true;
        }
        tx.wake_after(OPENING_POLL_INTERVAL);
        return false;
    }
    let changed = match &mut state.screen {
        Screen::Record(record) => record::poll(record, now, tx),
        Screen::Edit(edit) => edit::poll(edit, now, tx),
        Screen::Opening(_) => false,
    };
    transition_if_saved(state);
    changed
}

/// Route keys to the active screen, then follow a take that just saved or a request to Record.
pub fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    // Nothing exists to act on while a take is still opening; keys are ignored (D-18).
    if matches!(&state.screen, Screen::Opening(_)) {
        return false;
    }
    let handled = match &mut state.screen {
        Screen::Record(record) => record::on_key(record, event, tx),
        Screen::Edit(edit) => edit::on_key(edit, event, tx),
        Screen::Opening(_) => false,
    };
    let leave = matches!(&state.screen, Screen::Edit(edit) if edit.leave_requested());
    if leave {
        state.show_record();
        return true;
    }
    transition_if_saved(state) || handled
}

/// Move to Edit when the Record screen reports a finalized take.
fn transition_if_saved(state: &mut State) -> bool {
    let path = match &state.screen {
        Screen::Record(record) => record.saved_take().map(Path::to_path_buf),
        Screen::Edit(_) | Screen::Opening(_) => None,
    };
    if let Some(path) = path {
        state.open_edit(&path);
        true
    } else {
        false
    }
}

/// The active screen's full page.
pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    match &state.screen {
        Screen::Record(_) => record::view(state, cx),
        Screen::Edit(_) => edit::view(state, state.dark, cx),
        Screen::Opening(opening) => {
            let dark = state.dark.unwrap_or(cx.system_dark());
            opening.view(Some(dark))
        }
    }
}

/// The Record screen with a launch problem shown inline (MOD-04 fallback), never a blank window.
fn fallback_record(message: String) -> Screen {
    let mut state = record::State::default();
    state.set_notice(message);
    Screen::Record(Box::new(state))
}

/// Start opening the newest `.aura` in `dir` (MOD-04), or `None` when the folder has no project.
///
/// The cheap directory lookup runs here; the project is loaded and rendered on the opening worker,
/// and a corrupt file or a missing source WAV becomes the `Err` the shell shows on Record.
fn reopen_most_recent(dir: &Path, silent: bool) -> Option<edit::Opening> {
    let path = autosave::most_recent_project(dir)?;
    Some(edit::Opening::begin_reopen(&path, silent))
}

/// A `--open <path.wav>` (or `--open=<path.wav>`) argument.
fn open_path(args: &[String]) -> Option<PathBuf> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--open" {
            return args.next().map(PathBuf::from);
        }
        if let Some(value) = arg.strip_prefix("--open=") {
            return Some(PathBuf::from(value));
        }
    }
    None
}

/// A `--open-project <path.aura>` (or `--open-project=<path.aura>`) argument.
fn open_project_path(args: &[String]) -> Option<PathBuf> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--open-project" {
            return args.next().map(PathBuf::from);
        }
        if let Some(value) = arg.strip_prefix("--open-project=") {
            return Some(PathBuf::from(value));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn open_reads_both_flag_forms() {
        assert_eq!(
            open_path(&args(&["--open", "take.wav"])),
            Some(PathBuf::from("take.wav"))
        );
        assert_eq!(
            open_path(&args(&["--open=C:\\t\\take-0001.wav"])),
            Some(PathBuf::from("C:\\t\\take-0001.wav"))
        );
        assert_eq!(open_path(&args(&["--theme", "dark"])), None);
        assert_eq!(
            open_path(&args(&["--open"])),
            None,
            "no value means no open"
        );
    }

    #[test]
    fn open_project_reads_both_flag_forms() {
        assert_eq!(
            open_project_path(&args(&["--open-project", "take.aura"])),
            Some(PathBuf::from("take.aura"))
        );
        assert_eq!(
            open_project_path(&args(&["--open-project=C:\\t\\take-0001.aura"])),
            Some(PathBuf::from("C:\\t\\take-0001.aura"))
        );
        assert_eq!(open_project_path(&args(&["--open", "take.wav"])), None);
    }

    #[test]
    fn a_corrupt_project_falls_back_to_record_with_a_notice() {
        let dir = test_dir("corrupt");
        std::fs::write(dir.join("take-0001.aura"), b"not a project")
            .expect("write the corrupt project");

        let mut opening = reopen_most_recent(&dir, true).expect("a project exists");
        let error = match opening.settle() {
            Some(Err(error)) => error,
            Some(Ok(_)) => panic!("a corrupt project must not open Edit"),
            None => panic!("the opening must settle"),
        };
        assert!(error.contains("Could not reopen"), "real reason: {error}");
        let screen = fallback_record(error);
        match screen {
            Screen::Record(state) => {
                assert!(
                    state
                        .notice()
                        .is_some_and(|notice| notice.contains("Could not reopen")),
                    "the notice explains the fallback"
                );
            }
            Screen::Edit(_) => panic!("a corrupt project must not open Edit"),
            Screen::Opening(_) => panic!("the opening must settle first"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_project_reopens_on_edit() {
        use aura_doc::{Edit, Project, Range};
        use aura_io::{Wav, WavFormat, write_wav};

        let dir = test_dir("reopen");
        let take = dir.join("take-0001.wav");
        let wav = Wav {
            sample_rate: 8_000,
            channels: 1,
            samples: vec![0.1; 800],
        };
        write_wav(&take, &wav, WavFormat::Pcm16).expect("write the take");
        let mut project = Project::new(wav);
        project.push(Edit::FadeIn {
            range: Range::new(0, 200),
        });
        let project_file = take.with_extension("aura");
        project
            .save(&project_file, &take)
            .expect("save the project");

        let mut opening = reopen_most_recent(&dir, true).expect("a project exists");
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("the newest project must load: {error}"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(state.file_name(), "take-0001.wav");
        assert_eq!(
            state.project_edits_len(),
            1,
            "the autosaved edit list is back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_project_with_a_missing_source_falls_back_with_the_real_notice() {
        use aura_doc::Project;
        use aura_io::{Wav, WavFormat, write_wav};

        let dir = test_dir("missing-source");
        let take = dir.join("take-0001.wav");
        let wav = Wav {
            sample_rate: 8_000,
            channels: 1,
            samples: vec![0.1; 800],
        };
        write_wav(&take, &wav, WavFormat::Pcm16).expect("write the take");
        let project_file = take.with_extension("aura");
        Project::new(wav)
            .save(&project_file, &take)
            .expect("save the project");
        std::fs::remove_file(&take).expect("remove the source WAV");

        let mut opening = reopen_most_recent(&dir, true).expect("a project exists");
        let error = match opening.settle() {
            Some(Err(error)) => error,
            Some(Ok(_)) => panic!("a missing source must fail, not panic"),
            None => panic!("the opening must settle"),
        };
        assert!(error.contains("Could not reopen"), "real reason: {error}");
        let screen = fallback_record(error);
        match screen {
            Screen::Record(state) => {
                assert!(
                    state
                        .notice()
                        .is_some_and(|notice| notice.contains("Could not reopen")),
                    "the notice names the stale project"
                );
            }
            Screen::Edit(_) => panic!("a stale project must not open Edit"),
            Screen::Opening(_) => panic!("the opening must settle first"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_project_falls_back_to_record_after_opening() {
        // A `--open-project` file that cannot be read must land on Record with a notice (MOD-04),
        // not a blank editor or a panic, once the opening worker reports its error.
        let dir = test_dir("unreadable-project");
        let missing = dir.join("take-0009.aura");
        let mut state = State {
            dark: None,
            screen: Screen::Opening(Box::new(edit::Opening::begin_project(&missing, true))),
        };

        state.settle_open();

        match state.screen {
            Screen::Record(record) => assert!(
                record
                    .notice()
                    .is_some_and(|notice| notice.contains("Could not open")),
                "the notice explains the fallback"
            ),
            Screen::Edit(_) => panic!("an unreadable project must not open Edit"),
            Screen::Opening(_) => panic!("the opening must settle first"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aura-ui-app-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        dir
    }
}

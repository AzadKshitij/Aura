//! The app shell: which screen owns the window, and the switches between them.
//!
//! Record is the default. A take that finishes saving moves to the Edit screen, and a take
//! opened with `--open <path.wav>` starts there directly (used for snapshots and tests). The
//! shell owns nothing about audio or drawing itself; it forwards to the screen's state.

use std::path::{Path, PathBuf};

use rune::{Cx, El, KeyEvent, Tx};

use crate::edit;
use crate::record;
use crate::theme::initial_dark;

/// Which screen is showing.
enum Screen {
    Record(Box<record::State>),
    Edit(Box<edit::State>),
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
        let screen = match open_path(rune::extra_args()) {
            Some(path) => Screen::Edit(Box::new(edit::State::open(&path, rune::is_headless()))),
            None => Screen::Record(Box::default()),
        };
        Self { dark, screen }
    }

    /// Show the Edit screen over the take just saved.
    fn open_edit(&mut self, path: &Path) {
        self.screen = Screen::Edit(Box::new(edit::State::open(path, rune::is_headless())));
    }

    /// Leave the take and start a fresh Record screen (the input reopens there).
    fn show_record(&mut self) {
        self.screen = Screen::Record(Box::default());
    }

    /// A `--scene selection` hook: show a take with a visible selection (snapshots).
    pub fn scene_selection(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.set_scene_selection();
        }
    }

    /// A `--scene trim` hook: select, trim, and keep the undo toast for a snapshot.
    pub fn scene_trim(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_trim();
        }
    }

    /// A `--scene cleanup` hook: open the Cleanup sheet with a pass on for a snapshot.
    pub fn scene_cleanup(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_cleanup();
        }
    }

    /// A `--scene export` hook: open the Export sheet on its idle form for a snapshot.
    pub fn scene_export(&mut self) {
        if let Screen::Edit(edit) = &mut self.screen {
            edit.scene_export();
        }
    }
}

impl record::Host for State {
    fn record_state(&self) -> Option<&record::State> {
        match &self.screen {
            Screen::Record(state) => Some(state),
            Screen::Edit(_) => None,
        }
    }

    fn record_state_mut(&mut self) -> Option<&mut record::State> {
        match &mut self.screen {
            Screen::Record(state) => Some(state),
            Screen::Edit(_) => None,
        }
    }
}

impl edit::Host for State {
    fn edit_state(&self) -> Option<&edit::State> {
        match &self.screen {
            Screen::Edit(state) => Some(state),
            Screen::Record(_) => None,
        }
    }

    fn edit_state_mut(&mut self) -> Option<&mut edit::State> {
        match &mut self.screen {
            Screen::Edit(state) => Some(state),
            Screen::Record(_) => None,
        }
    }

    fn leave_edit(&mut self) {
        self.show_record();
    }
}

/// Poll the active screen, then follow a take that just finished saving onto Edit.
pub fn poll(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    let changed = match &mut state.screen {
        Screen::Record(record) => record::poll(record, now, tx),
        Screen::Edit(edit) => edit::poll(edit, now, tx),
    };
    transition_if_saved(state);
    changed
}

/// Route keys to the active screen, then follow a take that just saved or a request to Record.
pub fn on_key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    let handled = match &mut state.screen {
        Screen::Record(record) => record::on_key(record, event, tx),
        Screen::Edit(edit) => edit::on_key(edit, event, tx),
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
        Screen::Edit(_) => None,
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
    }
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
}

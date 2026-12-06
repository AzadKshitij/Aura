//! The app shell: which screen owns the window, and the switches between them.
//!
//! Record is the default. A take that finishes saving moves to the Edit screen, and a take
//! opened with `--open <path.wav>` starts there directly (used for snapshots and tests). The
//! shell owns nothing about audio or drawing itself; it forwards to the screen's state.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rune::color::Color;
use rune::{Cx, El, FileDialogOptions, Key, KeyEvent, Tx, col, el, row, text};

use crate::components::{button_primary, button_secondary, sheet};
use crate::edit;
use crate::library;
use crate::record;
use crate::theme::{Theme, initial_dark, radius, space};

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
    /// The screen an open was started from, restored when it fails or is cancelled.
    return_screen: Option<Box<Screen>>,
    /// A file drag the window accepts is over it.
    drop_hover: bool,
    /// A file drag the window refuses is over it.
    drop_reject_hover: bool,
    /// The name of the file a drag is carrying, for the overlay's line.
    drop_name: Option<String>,
    /// Why the drag over the window is refused ("Stop the recording first."), for its overlay.
    drop_reason: Option<&'static str>,
    /// A drop waiting on the `Open this file?` confirmation over a loaded take.
    pending_drop: Option<PathBuf>,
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
            let recordings = record::recordings_dir();
            let imports = library::imports_dir();
            match reopen_most_recent(&recordings, &imports, headless) {
                Some(opening) => Screen::Opening(Box::new(opening)),
                None => Screen::Record(Box::default()),
            }
        };
        Self {
            dark,
            screen,
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
        }
    }

    /// Show the Edit screen over the take just saved: read and render it on an `Opening` worker so
    /// the window never blocks (D-18).
    fn open_edit(&mut self, path: &Path) {
        self.screen = Screen::Opening(Box::new(edit::Opening::begin_take(
            path,
            rune::is_headless(),
        )));
    }

    /// Open a file the person picked or dropped, remembering the screen to come back to if the
    /// open fails or is cancelled. A `.aura` loads; an audio file is imported first.
    ///
    /// The opening screen is built first and then swapped in, so opening never constructs (and so
    /// never opens the microphone for) a throwaway Record screen. A replaced `Opening` is
    /// cancelled before it is dropped: its worker may still be writing a working WAV that nothing
    /// would install, and a cancelled import removes it.
    pub(crate) fn open_file(&mut self, path: &Path) {
        let opening = Screen::Opening(Box::new(edit::Opening::begin(path, rune::is_headless())));
        let previous = std::mem::replace(&mut self.screen, opening);
        match previous {
            Screen::Opening(mut opening) => opening.cancel(),
            // A real screen stays the one a failure or a cancel returns to; an opening never
            // replaces it.
            screen => self.return_screen = Some(Box::new(screen)),
        }
    }

    /// Why a file cannot be opened right now, or `Ok(())` when it can. A live take or an open
    /// sheet must be dealt with first, so nothing the person is working on is thrown away.
    fn block_reason(&self) -> Result<(), &'static str> {
        match &self.screen {
            Screen::Record(record) if record.is_recording() => Err("Stop the recording first."),
            Screen::Edit(edit) if edit.sheet_open() => Err("Close the sheet first."),
            _ => Ok(()),
        }
    }

    /// Whether the window takes a file drag of `paths`: one supported file, and no take or sheet
    /// in the way. Anything else shows the refuse state instead.
    fn drop_accepts(&self, paths: &[PathBuf]) -> bool {
        matches!(library::plan_audio(paths), library::DropPlan::Open(_))
            && self.block_reason().is_ok()
    }

    /// What a drop of `paths` does: refuse it with one inline reason, ask before replacing a
    /// loaded take, or open the file.
    fn handle_drop(&mut self, paths: &[PathBuf]) {
        self.drop_hover = false;
        self.drop_reject_hover = false;
        match library::plan_audio(paths) {
            library::DropPlan::Reject(reason) => self.notice(reason.to_owned()),
            library::DropPlan::Open(path) => {
                if let Err(reason) = self.block_reason() {
                    self.notice(reason.to_owned());
                    return;
                }
                if matches!(&self.screen, Screen::Edit(edit) if edit.has_take()) {
                    self.drop_name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned());
                    self.pending_drop = Some(path);
                    return;
                }
                self.open_file(&path);
            }
        }
    }

    /// Show `message` inline on the screen that owns the window. While a take opens there is no
    /// screen to write to, so it is dropped.
    fn notice(&mut self, message: String) {
        match &mut self.screen {
            Screen::Record(record) => record.set_notice(message),
            Screen::Edit(edit) => edit.set_notice(message),
            Screen::Opening(_) => {}
        }
    }

    /// Keep the take open: the pending drop is forgotten, the screen stays where it was.
    fn cancel_pending_drop(&mut self) {
        self.pending_drop = None;
        self.drop_name = None;
        self.drop_reason = None;
    }

    /// Replace the loaded take with the pending drop.
    fn accept_pending_drop(&mut self) {
        let Some(path) = self.pending_drop.take() else {
            return;
        };
        self.drop_hover = false;
        self.drop_reject_hover = false;
        self.drop_name = None;
        self.drop_reason = None;
        self.open_file(&path);
    }

    /// Clear everything the drop overlay and its confirmation hold.
    fn clear_drop_state(&mut self) {
        self.pending_drop = None;
        self.drop_hover = false;
        self.drop_reject_hover = false;
        self.drop_name = None;
        self.drop_reason = None;
    }

    /// Leave the take and start a fresh Record screen (the input reopens there).
    fn show_record(&mut self) {
        self.screen = Screen::Record(Box::default());
    }

    /// Turn a finished opening into Edit, or restore the screen it came from with the real notice
    /// when it fails (MOD-04). Shared by [`poll`] and the snapshot settle, so both take the one
    /// code path.
    fn install_opened(&mut self, result: Option<Result<edit::State, String>>) -> bool {
        let Some(result) = result else {
            return false;
        };
        // The drop overlay and its confirmation belong to the attempt that just settled.
        self.clear_drop_state();
        match result {
            Ok(state) => {
                self.return_screen = None;
                self.screen = Screen::Edit(Box::new(state));
            }
            Err(message) => {
                match self.return_screen.take() {
                    Some(mut screen) => {
                        match screen.as_mut() {
                            Screen::Record(record) => record.set_notice(message),
                            Screen::Edit(edit) => edit.set_notice(message),
                            // `open_file` never saves an opening screen; nothing to write to.
                            Screen::Opening(_) => {}
                        }
                        self.screen = *screen;
                    }
                    None => self.screen = fallback_record(message),
                }
            }
        }
        true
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

    /// A `--scene record-menu` hook: the Record screen with its `···` overflow open (REC-12).
    pub fn scene_record_menu(&mut self) {
        self.settle_open();
        self.show_record();
        if let Screen::Record(record) = &mut self.screen {
            record.open_menu();
        }
    }

    /// A `--scene drop` hook: Record with a file drag over the window, for the accept overlay.
    pub fn scene_drop(&mut self) {
        self.settle_open();
        self.show_record();
        self.drop_hover = true;
        self.drop_name = Some("voice memo.flac".to_owned());
    }

    /// A `--scene drop-confirm` hook: the `Open this file?` confirmation over a loaded take
    /// (`--open`), for the replace sheet.
    pub fn scene_drop_confirm(&mut self) {
        self.settle_open();
        if matches!(self.screen, Screen::Edit(_)) {
            self.pending_drop = Some(PathBuf::from("C:\\music\\voice memo.flac"));
            self.drop_name = Some("voice memo.flac".to_owned());
        }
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

    /// A pick or a drop on Record opens through the shell, so a failure lands back on Record.
    fn open_path(&mut self, path: PathBuf) {
        self.open_file(&path);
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
    // While a take opens, Esc cancels it and goes back to the screen it came from; every other
    // key is ignored (D-18).
    if let Screen::Opening(opening) = &mut state.screen {
        if matches!(event.key, Key::Escape) {
            opening.cancel();
            state.screen = state
                .return_screen
                .take()
                .map_or_else(|| Screen::Record(Box::default()), |screen| *screen);
            return true;
        }
        return false;
    }
    // A drop waiting on its confirmation is modal: Esc keeps the take, every other key waits.
    if state.pending_drop.is_some() {
        if matches!(event.key, Key::Escape) && !tx.key_repeat() {
            state.cancel_pending_drop();
        }
        return true;
    }
    // Ctrl+O opens a recording from either screen (REC-12), through one picker.
    if edit::is_command_key(event, 'o') {
        if !tx.key_repeat() {
            if let Err(reason) = state.block_reason() {
                state.notice(reason.to_owned());
                return true;
            }
            if let Screen::Record(record) = &mut state.screen {
                record.close_overlays();
            }
            let options = FileDialogOptions {
                title: "Open recording".to_owned(),
                ..FileDialogOptions::default()
            }
            .filter("Audio or project", &["wav", "flac", "mp3", "aura"]);
            tx.open_file(options, |s: &mut State, result, _| match result {
                Ok(Some(path)) => s.open_file(&path),
                Ok(None) => {}
                Err(error) => s.notice(error.to_string()),
            });
        }
        return true;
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

/// The active screen's full page, with the whole-window file drop and its overlays.
pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    let page = match &state.screen {
        Screen::Record(_) => record::view(state, cx),
        Screen::Edit(_) => edit::view(state, state.dark, cx),
        Screen::Opening(opening) => {
            let dark = state.dark.unwrap_or(cx.system_dark());
            opening.view(Some(dark))
        }
    };
    let theme = Theme::of(state.dark.unwrap_or(cx.system_dark()));

    let mut root = el()
        .w_full()
        .h_full()
        .child(page)
        .on_drop_files(|s: &mut State, files, _| s.handle_drop(files))
        .accepts_drag(|s: &State, paths| s.drop_accepts(paths))
        .on_drop_hover(|s: &mut State, over, tx| {
            s.drop_hover = over;
            s.drop_reject_hover = false;
            s.drop_name = if over { drag_file_name(tx) } else { None };
        })
        .on_drop_rejected(|s: &mut State, files, _| {
            let reason = match library::plan_audio(files) {
                library::DropPlan::Reject(reason) => reason,
                library::DropPlan::Open(_) => {
                    s.block_reason().err().unwrap_or("Can't open that file.")
                }
            };
            s.notice(reason.to_owned());
            s.drop_reject_hover = false;
            s.drop_reason = None;
        })
        .on_drop_rejected_hover(|s: &mut State, over, tx| {
            s.drop_reject_hover = over;
            if over {
                s.drop_name = drag_file_name(tx);
                s.drop_reason = match tx.drag_paths() {
                    Some(paths) => match library::plan_audio(paths) {
                        library::DropPlan::Reject(reason) => Some(reason),
                        library::DropPlan::Open(_) => s.block_reason().err(),
                    },
                    None => s.block_reason().err(),
                };
            } else {
                s.drop_name = None;
                s.drop_reason = None;
            }
        });

    if state.drop_hover || state.drop_reject_hover {
        root = root.child(drop_overlay(&theme, state));
    }
    if state.pending_drop.is_some() && matches!(state.screen, Screen::Edit(_)) {
        root = root.child(drop_confirm(&theme, state));
    }
    root
}

/// The dragged file's name, for the drop overlay's line.
fn drag_file_name(tx: &Tx) -> Option<String> {
    tx.drag_paths()
        .and_then(|paths| paths.first())
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
}

/// The whole-window drop state (REC-12, design contract delta 10): an ink scrim at 24% over
/// everything, with one centred chip that names the file, or the one inline reason row that
/// refuses it. Nothing else on the screen moves.
fn drop_overlay(t: &Theme, state: &State) -> El {
    let reject = state.drop_reject_hover;
    let content = if reject {
        drop_reason_row(t, state.drop_reason.unwrap_or("Can't open that file."))
    } else {
        drop_chip(t, state.drop_name.as_deref())
    };
    let label = if reject {
        format!(
            "Can't open that file: {}",
            state.drop_reason.unwrap_or("unknown reason")
        )
    } else {
        match &state.drop_name {
            Some(name) => format!("Drop to open: {name}"),
            None => "Drop to open".to_owned(),
        }
    };

    col()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(t.text.alpha(0.24))
        .role("status")
        .label(label)
        .child(content)
}

/// The accept state: `Drop to open` in ink inside a 999 px paper chip, the dragged file's name in
/// mono beside it, and the signal hairline as the one accent.
fn drop_chip(t: &Theme, name: Option<&str>) -> El {
    let mut chip = row()
        .h(40.0)
        .px(space::MD)
        .gap(space::SM)
        .center_y()
        .radius(radius::FULL)
        .fill(t.surface)
        .border(1.0, t.signal)
        .child(
            text("Drop to open")
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.text),
        );
    if let Some(name) = name {
        chip = chip.child(
            text(name.to_owned())
                .nowrap()
                .font(t.mono(13.0, 500.0))
                .color(t.text_muted),
        );
    }
    chip
}

/// The refuse state: the same inline reason row a recoverable error uses, in its error tokens.
fn drop_reason_row(t: &Theme, reason: &str) -> El {
    row()
        .max_w(560.0)
        .padding(space::SM + 4.0)
        .gap(space::SM)
        .items_center()
        .radius(radius::MD)
        .fill(t.error_tint)
        .border(1.0, t.error)
        .role("alert")
        .label(reason)
        .child(
            text(reason.to_owned())
                .wrap()
                .font(t.ui(14.0, 400.0))
                .color(t.error),
        )
}

/// The replace confirmation (REC-12, design contract delta 11): a drop over a loaded take opens
/// the Export sheet's 440 px surface and asks before the take behind it is swapped for the new
/// file. `Cancel` keeps it; `Open` is the sheet's one primary action.
fn drop_confirm(t: &Theme, state: &State) -> El {
    let body = col()
        .w_full()
        .gap(space::XS)
        .children(state.drop_name.iter().map(|name| {
            text(name.clone())
                .nowrap()
                .font(t.mono(13.0, 500.0))
                .color(t.text_muted)
        }))
        .child(
            text("Your current take stays saved and can be reopened from Recent.")
                .wrap()
                .font(t.ui(14.0, 400.0))
                .color(t.text),
        );
    let content = col().w_full().gap(space::MD).child(body).child(
        row()
            .w_full()
            .gap(space::SM)
            .justify_end()
            .child(
                button_secondary(t, "Cancel", false)
                    .key("drop-cancel")
                    .on_press(|s: &mut State| s.cancel_pending_drop()),
            )
            .child(
                button_primary(t, "Open", false)
                    .key("drop-open")
                    .on_press(|s: &mut State| s.accept_pending_drop()),
            ),
    );

    col()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(Color::BLACK.alpha(0.20))
        .child(sheet(t, "Open this file?", 440.0, content, false))
}

/// The Record screen with a launch problem shown inline (MOD-04 fallback), never a blank window.
fn fallback_record(message: String) -> Screen {
    let mut state = record::State::default();
    state.set_notice(message);
    Screen::Record(Box::new(state))
}

/// Start opening the newest `.aura` in the recordings or imports folder (MOD-04), or `None` when
/// neither has a project.
///
/// The cheap directory lookup runs here; the project is loaded and rendered on the opening worker,
/// and a corrupt file or a missing source WAV becomes the `Err` the shell shows on Record.
fn reopen_most_recent(recordings: &Path, imports: &Path, silent: bool) -> Option<edit::Opening> {
    let entry = library::recent_projects_in(&[recordings, imports], 1)
        .into_iter()
        .next()?;
    Some(edit::Opening::begin_reopen(&entry.project_file, silent))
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

        let imports = dir.join("imports");
        let mut opening = reopen_most_recent(&dir, &imports, true).expect("a project exists");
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

        let imports = dir.join("imports");
        let mut opening = reopen_most_recent(&dir, &imports, true).expect("a project exists");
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

        let imports = dir.join("imports");
        let mut opening = reopen_most_recent(&dir, &imports, true).expect("a project exists");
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
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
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

    #[test]
    fn the_newest_project_in_imports_also_reopens_on_edit() {
        use aura_doc::Project;
        use aura_io::{Wav, WavFormat, write_wav};

        let dir = test_dir("reopen-imports");
        let recordings = dir.join("recordings");
        let imports = dir.join("imports");
        std::fs::create_dir_all(&recordings).expect("create the recordings folder");
        std::fs::create_dir_all(&imports).expect("create the imports folder");

        let take = imports.join("Voice Memo.wav");
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.1; 480],
        };
        write_wav(&take, &wav, WavFormat::Pcm16).expect("write the working take");
        let project_file = take.with_extension("aura");
        Project::new(wav)
            .with_origin(dir.join("Voice Memo.flac"))
            .save(&project_file, &take)
            .expect("save the import's project");

        let mut opening =
            reopen_most_recent(&recordings, &imports, true).expect("an import exists");
        let state = match opening.settle() {
            Some(Ok(state)) => state,
            Some(Err(error)) => panic!("the imported project must load: {error}"),
            None => panic!("the opening must settle"),
        };
        assert_eq!(
            state.project_edits_len(),
            0,
            "the imported project's edit list is back"
        );
        assert_eq!(
            state.file_name(),
            "Voice Memo.flac",
            "a reopened import keeps its original file name in the title"
        );
        assert_eq!(
            state.path(),
            take.as_path(),
            "the reopened project's working WAV is the take"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_open_file_restores_the_previous_screen_with_the_reason() {
        let dir = test_dir("failed-open");
        let missing = dir.join("take-0009.aura");

        let mut state = State {
            dark: None,
            screen: Screen::Record(Box::default()),
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
        };
        state.open_file(&missing);
        state.settle_open();
        match state.screen {
            Screen::Record(record) => assert!(
                record
                    .notice()
                    .is_some_and(|notice| notice.contains("Could not open")),
                "the real reason is written inline on the screen it came from"
            ),
            Screen::Edit(_) => panic!("a failed open must not land on Edit"),
            Screen::Opening(_) => panic!("the opening must settle first"),
        }
        assert!(
            state.return_screen.is_none(),
            "the saved screen was consumed, not left behind"
        );

        // The same rule on an Edit screen: the notice lands there, not on a fresh Record screen.
        use aura_io::{Wav, WavFormat, write_wav};

        let take = dir.join("take-0001.wav");
        write_wav(
            &take,
            &Wav {
                sample_rate: 48_000,
                channels: 1,
                samples: vec![0.1; 480],
            },
            WavFormat::Pcm16,
        )
        .expect("write the take");
        let mut state = State {
            dark: None,
            screen: Screen::Edit(Box::new(edit::State::open(&take, true))),
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
        };
        state.open_file(&missing);
        state.settle_open();
        match state.screen {
            Screen::Edit(edit) => assert!(
                edit.notice()
                    .is_some_and(|notice| notice.contains("Could not open")),
                "the Edit screen keeps the real reason inline"
            ),
            Screen::Record(_) | Screen::Opening(_) => {
                panic!("the Edit screen it came from must come back")
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_cancels_an_opening_and_restores_the_return_screen() {
        let dir = test_dir("cancel-open");
        let missing = dir.join("take-0009.aura");
        let mut state = State {
            dark: None,
            screen: Screen::Record(Box::default()),
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
        };

        state.open_file(&missing);
        assert!(
            matches!(state.screen, Screen::Opening(_)),
            "the opening screen paints at once"
        );
        let mut tx = Tx::default();
        assert!(
            on_key(
                &mut state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default(),
                },
                &mut tx
            ),
            "Esc is handled while a take opens"
        );
        assert!(
            matches!(state.screen, Screen::Record(_)),
            "the screen it came from is back"
        );
        assert!(state.return_screen.is_none(), "the saved screen was used");

        // With nothing to go back to, Esc still lands somewhere sensible.
        let mut state = State {
            dark: None,
            screen: Screen::Opening(Box::new(edit::Opening::begin(&missing, true))),
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
        };
        assert!(on_key(
            &mut state,
            &KeyEvent {
                key: Key::Escape,
                mods: Default::default(),
            },
            &mut tx
        ));
        assert!(
            matches!(state.screen, Screen::Record(_)),
            "a cancelled launch open falls back to Record"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A shell State around `screen`, with no drop in flight.
    fn shell(screen: Screen) -> State {
        State {
            dark: None,
            screen,
            return_screen: None,
            drop_hover: false,
            drop_reject_hover: false,
            drop_name: None,
            drop_reason: None,
            pending_drop: None,
        }
    }

    /// A written take for an Edit screen.
    fn write_take(dir: &Path) -> PathBuf {
        use aura_io::{Wav, WavFormat, write_wav};

        let take = dir.join("take-0001.wav");
        write_wav(
            &take,
            &Wav {
                sample_rate: 48_000,
                channels: 1,
                samples: vec![0.1; 480],
            },
            WavFormat::Pcm16,
        )
        .expect("write the take");
        take
    }

    #[test]
    fn a_drop_of_two_files_is_refused_inline_and_stays_on_record() {
        let mut state = shell(Screen::Record(Box::default()));
        state.handle_drop(&[PathBuf::from("a.wav"), PathBuf::from("b.flac")]);
        match &state.screen {
            Screen::Record(record) => assert_eq!(
                record.notice(),
                Some("Drop one file at a time."),
                "one reason, on the screen that refused it"
            ),
            Screen::Edit(_) | Screen::Opening(_) => panic!("a refused drop stays on Record"),
        }
    }

    #[test]
    fn a_drop_on_edit_with_a_loaded_take_asks_before_replacing_it() {
        let dir = test_dir("drop-confirm");
        let take = write_take(&dir);
        let dropped = dir.join("voice memo.flac");
        let mut state = shell(Screen::Edit(Box::new(edit::State::open(&take, true))));

        state.handle_drop(std::slice::from_ref(&dropped));

        assert!(
            matches!(state.screen, Screen::Edit(_)),
            "the take stays open while the question waits"
        );
        assert_eq!(
            state.pending_drop.as_deref(),
            Some(dropped.as_path()),
            "the drop is remembered, not started"
        );
        assert_eq!(
            state.drop_name.as_deref(),
            Some("voice memo.flac"),
            "the confirmation names the file"
        );

        // Accepting it replaces the take and starts the open.
        state.accept_pending_drop();
        assert!(
            matches!(state.screen, Screen::Opening(_)),
            "Open starts opening the file"
        );
        assert!(state.pending_drop.is_none(), "the question is answered");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_drop_while_a_sheet_is_open_asks_to_close_it_first() {
        let dir = test_dir("drop-sheet");
        let take = write_take(&dir);
        let mut edit = edit::State::open(&take, true);
        edit.scene_shortcuts();
        assert!(edit.sheet_open(), "the keyboard map is up");
        let mut state = shell(Screen::Edit(Box::new(edit)));

        state.handle_drop(&[PathBuf::from("voice memo.flac")]);

        match &state.screen {
            Screen::Edit(edit) => assert_eq!(
                edit.notice(),
                Some("Close the sheet first."),
                "the reason is written on the screen"
            ),
            Screen::Record(_) | Screen::Opening(_) => panic!("the sheet's screen stays put"),
        }
        assert!(
            state.pending_drop.is_none(),
            "nothing is opened behind a sheet"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_or_two_files_is_not_an_accepted_drag() {
        let dir = test_dir("drop-accepts");
        let state = shell(Screen::Record(Box::default()));
        assert!(
            !state.drop_accepts(std::slice::from_ref(&dir)),
            "a folder is refused"
        );
        assert!(
            !state.drop_accepts(&[PathBuf::from("a.wav"), PathBuf::from("b.wav")]),
            "two files are refused"
        );
        assert!(
            state.drop_accepts(&[PathBuf::from("voice.flac")]),
            "one audio file is taken"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_cancels_a_pending_drop_and_keeps_the_take() {
        let dir = test_dir("drop-escape");
        let take = write_take(&dir);
        let mut state = shell(Screen::Edit(Box::new(edit::State::open(&take, true))));
        state.handle_drop(&[PathBuf::from("voice memo.flac")]);
        assert!(state.pending_drop.is_some(), "the drop is waiting");

        let mut tx = Tx::default();
        assert!(
            on_key(
                &mut state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default(),
                },
                &mut tx
            ),
            "Esc answers the question"
        );
        assert!(state.pending_drop.is_none(), "the drop is forgotten");
        assert!(
            matches!(state.screen, Screen::Edit(_)),
            "the take is still open"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_import_restores_the_open_take_with_the_reason() {
        let dir = test_dir("import-fails");
        let take = write_take(&dir);
        let corrupt = dir.join("voice memo.flac");
        std::fs::write(&corrupt, [0u8; 200]).expect("write the corrupt flac");
        let edit = edit::State::open(&take, true);
        let (path, name) = (edit.path().to_path_buf(), edit.file_name().to_owned());
        let mut state = shell(Screen::Edit(Box::new(edit)));

        state.open_file(&corrupt);
        assert!(
            matches!(state.screen, Screen::Opening(_)),
            "the opening paints at once"
        );
        state.settle_open();

        match &state.screen {
            Screen::Edit(edit) => {
                assert_eq!(edit.path(), path.as_path(), "the same take is still open");
                assert_eq!(edit.file_name(), name, "its title is unchanged");
                assert!(
                    edit.notice()
                        .is_some_and(|notice| notice.contains("Could not open")),
                    "the failure is written inline, got {:?}",
                    edit.notice()
                );
            }
            Screen::Record(_) | Screen::Opening(_) => {
                panic!("a failed import must restore the take it came from")
            }
        }
        assert!(
            state.return_screen.is_none(),
            "the saved screen was consumed, not left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctrl_o_asks_for_a_recording_from_edit() {
        let dir = test_dir("ctrl-o");
        let take = write_take(&dir);
        let mut state = shell(Screen::Edit(Box::new(edit::State::open(&take, true))));
        let mut tx = Tx::default();
        assert!(
            on_key(&mut state, &command('o'), &mut tx),
            "the shell takes Ctrl+O, not the canvas shortcut for O"
        );
        assert!(
            matches!(state.screen, Screen::Edit(_)),
            "the picker answers on a later frame"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctrl_o_does_not_open_behind_a_sheet() {
        let dir = test_dir("ctrl-o-sheet");
        let take = write_take(&dir);
        let mut edit = edit::State::open(&take, true);
        edit.scene_shortcuts();
        let mut state = shell(Screen::Edit(Box::new(edit)));
        let mut tx = Tx::default();
        assert!(on_key(&mut state, &command('o'), &mut tx));
        match &state.screen {
            Screen::Edit(edit) => assert_eq!(
                edit.notice(),
                Some("Close the sheet first."),
                "the reason is written on the screen"
            ),
            Screen::Record(_) | Screen::Opening(_) => panic!("the sheet's screen stays put"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The platform command chord for `ch`, as Rune reports it.
    fn command(ch: char) -> KeyEvent {
        KeyEvent {
            key: Key::Command(ch),
            mods: rune::Mods {
                ctrl: true,
                cmd: true,
                ..Default::default()
            },
        }
    }

    fn test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aura-ui-app-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test folder");
        dir
    }
}

//! Aura UI: Rune views only.
//!
//! The crate holds the reusable component layer, the real Record and Edit screens, and the
//! gallery that proves the components. Record is the default window; `--gallery` opens the
//! gallery, `--open <take.wav>` starts on Edit with that take, and `--open-project <file.aura>`
//! starts on Edit with a saved project. A launch with no flags starts on Record (D-26).

#![forbid(unsafe_code)]

pub mod app;
pub mod autosave;
mod cleanup_dock;
pub mod components;
pub mod edit;
pub mod gallery;
pub mod icons;
pub mod library;
pub mod record;
pub mod theme;
mod timecode;
pub mod window;

const FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/InstrumentSans.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono.ttf"),
];

/// Snapshots: `--scene selection` opens a take with a selection set; `--scene trim` trims it
/// and keeps the undo toast up; `--scene cleanup` opens the Cleanup sheet with noise, de-hum and
/// de-ess on; `--scene export` opens the Export sheet; `--scene shortcuts` opens the `?` keyboard
/// map; `--scene menu` opens the `···` overflow, `--scene fade` the Fade menu, `--scene speed` the narrow speed dropdown, and
/// `--scene icons-zoomed` the 4× fade-icon proof; `--scene record` shows the Record screen even
/// when a take was opened. `--scene record-menu` opens the Record screen's `···` overflow,
/// `--scene drop` the accept overlay over Record, and `--scene drop-confirm` the replace question
/// over a take opened with `--open`. Drive one with, for example:
///
/// `aura-app --open take.wav --theme light --scene cleanup --settle --snap cleanup-sheet-light.png`
///
/// The icon captures are light-theme scenes; 1440 × 1024 leaves the toolbar room for the full
/// action words beside their icons:
///
/// ```text
/// aura-app --theme light --scene record --size 1280x800 --settle --snap record-icons.png
/// aura-app --open take.wav --scene selection --size 1440x1024 --settle --snap edit-icons.png
/// aura-app --open take.wav --scene cleanup --size 1440x1024 --settle --snap cleanup-icons.png
/// aura-app --open take.wav --scene export --size 1440x1024 --settle --snap export-icons.png
/// ```
type Scene = (&'static str, fn(&mut app::State));
const APP_SCENES: &[Scene] = &[
    ("record", app::State::scene_record),
    ("record-menu", app::State::scene_record_menu),
    ("drop", app::State::scene_drop),
    ("drop-confirm", app::State::scene_drop_confirm),
    ("selection", app::State::scene_selection),
    ("trim", app::State::scene_trim),
    ("cleanup", app::State::scene_cleanup),
    ("cleanup-fine", app::State::scene_cleanup_fine),
    ("cleanup-menu", app::State::scene_cleanup_menu),
    ("export", app::State::scene_export),
    ("shortcuts", app::State::scene_shortcuts),
    ("menu", app::State::scene_menu),
    ("fade", app::State::scene_fade),
    ("speed", app::State::scene_speed),
    ("normalize", app::State::scene_normalize),
    ("markers", app::State::scene_markers),
    ("icons-zoomed", app::State::scene_icons_zoomed),
];

/// Open the app window, or the component gallery with `--gallery`.
pub fn run() {
    if rune::extra_args().iter().any(|arg| arg == "--gallery") {
        run_gallery();
    } else {
        run_app();
    }
}

fn run_app() {
    // Restore the denoise backend the person chose in an earlier run (D-19, D-20). An
    // environment override still wins, so a development run is not changed by the saved file.
    if aura_ai::config::backend_from_env().is_none() {
        aura_ai::select_for_session(aura_ai::config::load_saved_selection());
    }
    let spec = rune::AppSpec::<app::State> {
        scenes: APP_SCENES,
        fonts: FONTS,
        families: ("Instrument Sans", "JetBrains Mono"),
        min_size: Some((1024.0, 640.0)),
        poll: Some(app::poll),
        on_key: Some(app::on_key),
        ..rune::AppSpec::new("Aura", (1280.0, 800.0), app::State::new, app::view)
    };
    rune::App::new(spec)
        .titlebar(rune::Titlebar::new(56.0).controls(false))
        .run();
}

fn run_gallery() {
    let spec = rune::AppSpec::<gallery::State> {
        scenes: &[],
        fonts: FONTS,
        families: ("Instrument Sans", "JetBrains Mono"),
        min_size: Some((1024.0, 640.0)),
        poll: Some(gallery::poll),
        ..rune::AppSpec::new("Aura", (1280.0, 900.0), gallery::State::new, gallery::view)
    };
    rune::App::new(spec)
        .titlebar(rune::Titlebar::new(56.0).controls(false))
        .run();
}

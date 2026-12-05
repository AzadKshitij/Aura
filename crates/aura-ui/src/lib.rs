//! Aura UI: Rune views only.
//!
//! The crate holds the reusable component layer, the real Record screen, and the gallery that
//! proves the components. Record is the default window; `--gallery` opens the gallery.

#![forbid(unsafe_code)]

pub mod components;
pub mod gallery;
pub mod record;
pub mod theme;

const FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/InstrumentSans.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono.ttf"),
];

/// Open the Record window, or the component gallery with `--gallery`.
pub fn run() {
    if rune::extra_args().iter().any(|arg| arg == "--gallery") {
        run_gallery();
    } else {
        run_record();
    }
}

fn run_record() {
    let spec = rune::AppSpec::<record::State> {
        scenes: &[],
        fonts: FONTS,
        families: ("Instrument Sans", "JetBrains Mono"),
        min_size: Some((1024.0, 640.0)),
        poll: Some(record::poll),
        on_key: Some(record::on_key),
        ..rune::AppSpec::new("Aura", (1280.0, 800.0), record::State::new, record::view)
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

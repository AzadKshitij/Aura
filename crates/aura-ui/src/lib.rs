//! Aura UI: Rune views only.
//!
//! This crate currently holds the reusable component layer and the gallery window that proves
//! it. The real recorder and editor screens will be built from these pieces.

#![forbid(unsafe_code)]

pub mod components;
pub mod gallery;
pub mod theme;

pub fn run() {
    let spec = rune::AppSpec::<gallery::State> {
        scenes: &[],
        fonts: &[
            include_bytes!("../assets/fonts/InstrumentSans.ttf"),
            include_bytes!("../assets/fonts/JetBrainsMono.ttf"),
        ],
        families: ("Instrument Sans", "JetBrains Mono"),
        min_size: Some((1024.0, 640.0)),
        poll: Some(gallery::poll),
        ..rune::AppSpec::new("Aura", (1280.0, 900.0), gallery::State::new, gallery::view)
    };
    rune::App::new(spec)
        .titlebar(rune::Titlebar::new(56.0).controls(false))
        .run();
}

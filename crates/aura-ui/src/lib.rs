//! Aura UI: Rune views only.

#![forbid(unsafe_code)]

use rune::tok::{self, type_};
use rune::{AppSpec, Cx, El, col, text};

#[derive(Default)]
struct State {}

fn view(_s: &State, _: &mut Cx<State>) -> El {
    let t = tok::theme(false);
    let paper = rune::color::hex("#F6F4EF").unwrap_or(t.bg);
    let ink = rune::color::hex("#171614").unwrap_or(t.text);
    let muted = rune::color::hex("#6F6A61").unwrap_or(t.text_secondary);
    col()
        .w_full()
        .h_full()
        .center()
        .gap(12.0)
        .fill(paper)
        .child(text("Aura").font(type_::TITLE).color(ink))
        .child(text("Rune smoke test").color(muted))
}

pub fn run() {
    rune::run(AppSpec::<State> {
        scenes: &[],
        ..AppSpec::new("Aura", (1280.0, 800.0), State::default, view)
    });
}

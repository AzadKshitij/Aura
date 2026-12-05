//! The component gallery: one scrollable page that proves every reusable piece.

use std::time::Duration;

use rune::{Cx, El, ScrollSpec, TextEdit, Tx, col, el, row, text};

use crate::components::{
    ChipTone, SliderSpec, button_compact, button_icon, button_primary, button_secondary,
    button_with_icon, chip, input_field, popover, segmented, sheet, slider, title_bar, toast,
    toggle, tooltip,
};
use crate::icons::Icon;
use crate::theme::{MOTION, Theme, initial_dark, space};

/// State for the gallery window.
pub struct State {
    /// The clicked theme choice, or `None` to follow the system.
    pub dark: Option<bool>,
    toggled: bool,
    slider: f32,
    segment: usize,
    /// The empty working field (its placeholder shows).
    field: TextEdit,
    /// A prefilled working field for the "active" specimen.
    filled: TextEdit,
    toast_until: f64,
    toast_message: &'static str,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        Self {
            dark: initial_dark(),
            toggled: false,
            slider: -18.0,
            segment: 0,
            field: TextEdit::new(""),
            filled: TextEdit::new("Late night thoughts"),
            toast_until: 0.0,
            toast_message: "Cleanup applied",
        }
    }
}

/// Hide the toast after its six-second lifetime.
pub fn poll(s: &mut State, now: f64, _tx: &mut Tx) -> bool {
    if s.toast_until > 0.0 && now >= s.toast_until {
        s.toast_until = 0.0;
        return true;
    }
    false
}

fn caption(t: &Theme, label: &str) -> El {
    text(label)
        .nowrap()
        .font(t.ui(12.0, 500.0))
        .color(t.text_muted)
}

fn specimen(t: &Theme, label: &str, content: El) -> El {
    col()
        .items_center()
        .gap(space::SM)
        .child(content)
        .child(caption(t, label))
}

fn specimen_row(_t: &Theme, items: Vec<El>) -> El {
    row().items_center().gap(space::XL).children(items)
}

fn section(t: &Theme, title: &str, body: El) -> El {
    col()
        .w_full()
        .gap(space::LG)
        .child(text(title).nowrap().font(t.ui(22.0, 600.0)).color(t.text))
        .child(el().w_full().h(1.0).fill(t.hairline).hairline())
        .child(body)
}

fn focus(t: &Theme, element: El) -> El {
    element.outline(2.0, 2.0, t.text)
}

fn noise_range(display: &str, disabled: bool) -> SliderSpec<'_> {
    SliderSpec {
        min: -60.0,
        max: 0.0,
        step: 1.0,
        display,
        label: "Noise floor",
        disabled,
    }
}

fn buttons_section(t: &Theme) -> El {
    let fire = button_primary(t, "Fire toast", Some(Icon::Check), false).on_press_tx(
        |s: &mut State, tx: &mut Tx| {
            s.toast_until = tx.clock() + 6.0;
            s.toast_message = "Cleanup applied";
            tx.wake_after(Duration::from_secs(6));
        },
    );

    let primary = specimen_row(
        t,
        vec![
            specimen(t, "Default · fires a toast", fire),
            specimen(
                t,
                "Disabled",
                button_primary(t, "Fire toast", Some(Icon::Check), true),
            ),
            specimen(
                t,
                "Focus",
                focus(t, button_primary(t, "Fire toast", Some(Icon::Check), false)),
            ),
            specimen(
                t,
                "Active",
                button_primary(t, "Fire toast", Some(Icon::Check), false).fill(t.signal_hover),
            ),
        ],
    );

    let secondary = specimen_row(
        t,
        vec![
            specimen(
                t,
                "Default",
                button_secondary(t, "Preview", Some(Icon::Play), false),
            ),
            specimen(
                t,
                "Disabled",
                button_secondary(t, "Preview", Some(Icon::Play), true),
            ),
            specimen(
                t,
                "Focus",
                focus(t, button_secondary(t, "Preview", Some(Icon::Play), false)),
            ),
            specimen(
                t,
                "Active",
                button_secondary(t, "Preview", Some(Icon::Play), false).fill(t.surface_subtle),
            ),
        ],
    );

    let icons = specimen_row(
        t,
        vec![
            specimen(
                t,
                "Default · tooltip + label",
                button_icon(t, Icon::Mic, "Microphone", Some("F1"), false),
            ),
            specimen(
                t,
                "Disabled",
                button_icon(t, Icon::Mic, "Microphone", None, true),
            ),
            specimen(
                t,
                "Focus",
                focus(t, button_icon(t, Icon::Mic, "Microphone", None, false)),
            ),
            specimen(
                t,
                "Active",
                button_icon(t, Icon::Mic, "Microphone", None, false).fill(t.surface_subtle),
            ),
        ],
    );

    let with_icon = specimen_row(
        t,
        vec![
            specimen(
                t,
                "Default",
                button_with_icon(t, Icon::Plus, "Add track", false),
            ),
            specimen(
                t,
                "Disabled",
                button_with_icon(t, Icon::Plus, "Add track", true),
            ),
            specimen(
                t,
                "Focus",
                focus(t, button_with_icon(t, Icon::Plus, "Add track", false)),
            ),
            specimen(
                t,
                "Active",
                button_with_icon(t, Icon::Plus, "Add track", false).fill(t.surface_subtle),
            ),
        ],
    );

    let compact = specimen_row(
        t,
        vec![
            specimen(
                t,
                "Compact · icon + word",
                button_compact(t, Icon::Trim, Some("Trim"), "Trim", Some("T"), false),
            ),
            specimen(
                t,
                "Compact · icon only",
                button_compact(t, Icon::Trim, None, "Trim", Some("T"), false),
            ),
            specimen(
                t,
                "Compact · disabled",
                button_compact(t, Icon::Trim, Some("Trim"), "Trim", Some("T"), true),
            ),
        ],
    );

    section(
        t,
        "Buttons",
        col()
            .gap(space::LG)
            .child(primary)
            .child(secondary)
            .child(icons)
            .child(with_icon)
            .child(compact),
    )
}

/// The whole icon set: each drawing at 16 pt with the theme's ink, so the gallery proves the
/// shapes as well as the components that carry them.
fn icons_section(t: &Theme) -> El {
    let mut rows = col().w_full().gap(space::MD);
    for chunk in Icon::ALL.chunks(7) {
        let mut line = row().items_center().gap(space::XL);
        for &icon in chunk {
            line = line.child(specimen(t, icon.name(), icon.el(t.text, 16.0)));
        }
        rows = rows.child(line);
    }
    section(t, "Icons", rows)
}

fn inputs_section(t: &Theme, s: &State) -> El {
    let default = input_field::<State>(
        t,
        &s.field,
        "Session title",
        "e.g. Episode 12",
        None,
        false,
        |s| &mut s.field,
    )
    .w(240.0);

    let disabled = input_field::<State>(
        t,
        &s.field,
        "Session title",
        "e.g. Episode 12",
        None,
        true,
        |s| &mut s.field,
    )
    .w(240.0);

    let focused = focus(
        t,
        input_field::<State>(
            t,
            &s.field,
            "Session title",
            "e.g. Episode 12",
            None,
            false,
            |s| &mut s.field,
        )
        .w(240.0),
    );

    let active = input_field::<State>(
        t,
        &s.filled,
        "Session title",
        "e.g. Episode 12",
        None,
        false,
        |s| &mut s.filled,
    )
    .w(240.0);

    let leading = input_field::<State>(
        t,
        &s.field,
        "Search",
        "Search takes",
        Some("⌕"),
        false,
        |s| &mut s.field,
    )
    .w(240.0);

    section(
        t,
        "Inputs",
        col()
            .gap(space::LG)
            .child(specimen_row(
                t,
                vec![
                    specimen(t, "Default", default),
                    specimen(t, "Disabled", disabled),
                    specimen(t, "Focus", focused),
                    specimen(t, "Active · typed", active),
                ],
            ))
            .child(specimen_row(t, vec![specimen(t, "Leading icon", leading)])),
    )
}

fn controls_section(t: &Theme, s: &State) -> El {
    let live_toggle = toggle(
        t,
        s.toggled,
        Some("On device"),
        Some("Nothing leaves this machine"),
        false,
    )
    .on_press(|s: &mut State| s.toggled = !s.toggled);

    let toggles = specimen_row(
        t,
        vec![
            specimen(t, "Default · live", live_toggle),
            specimen(
                t,
                "Disabled",
                toggle(
                    t,
                    false,
                    Some("On device"),
                    Some("Nothing is uploaded"),
                    true,
                ),
            ),
            specimen(
                t,
                "Focus",
                focus(
                    t,
                    toggle(
                        t,
                        true,
                        Some("On device"),
                        Some("Nothing is uploaded"),
                        false,
                    ),
                ),
            ),
            specimen(
                t,
                "Active",
                toggle(
                    t,
                    true,
                    Some("On device"),
                    Some("Nothing is uploaded"),
                    false,
                ),
            ),
        ],
    );

    let live_segment = segmented::<State>(
        t,
        &["Clean", "Original"],
        s.segment,
        "Playback view",
        false,
        |s, i| s.segment = i,
    )
    .w(220.0);

    let segments = specimen_row(
        t,
        vec![
            specimen(t, "Default · live", live_segment),
            specimen(
                t,
                "Disabled",
                segmented::<State>(
                    t,
                    &["Clean", "Original"],
                    0,
                    "Playback view",
                    true,
                    |_, _| {},
                )
                .w(220.0),
            ),
            specimen(
                t,
                "Focus",
                focus(
                    t,
                    segmented::<State>(
                        t,
                        &["Clean", "Original"],
                        0,
                        "Playback view",
                        false,
                        |_, _| {},
                    )
                    .w(220.0),
                ),
            ),
            specimen(
                t,
                "Active",
                segmented::<State>(
                    t,
                    &["Clean", "Original"],
                    1,
                    "Playback view",
                    false,
                    |_, _| {},
                )
                .w(220.0),
            ),
        ],
    );

    let live_display = format!("{:.0} dB", s.slider).replace('-', "−");
    let live_slider = slider::<State>(t, s.slider, noise_range(&live_display, false), |s, v| {
        s.slider = v
    });
    let sliders = row().items_center().gap(space::LG).children(vec![
        specimen(t, "Default · live", live_slider),
        specimen(
            t,
            "Disabled",
            slider::<State>(t, -20.0, noise_range("−20 dB", true), |_, _| {}),
        ),
        specimen(
            t,
            "Focus",
            focus(
                t,
                slider::<State>(t, -20.0, noise_range("−20 dB", false), |_, _| {}),
            ),
        ),
        specimen(
            t,
            "Active",
            slider::<State>(t, -6.0, noise_range("−6 dB", false), |_, _| {}),
        ),
    ]);

    let chips = row().items_center().gap(space::SM).children(vec![
        chip(t, ChipTone::Ready, "On device", true),
        chip(t, ChipTone::Ready, "Local model", true),
        chip(t, ChipTone::Neutral, "Mono · 48 kHz", false),
    ]);

    section(
        t,
        "Controls",
        col()
            .gap(space::LG)
            .child(toggles)
            .child(segments)
            .child(sliders)
            .child(
                row()
                    .items_center()
                    .gap(space::MD)
                    .child(caption(t, "Chips"))
                    .child(chips),
            ),
    )
}

fn menu_row(t: &Theme, icon: Icon, label: &str) -> El {
    row()
        .h(32.0)
        .px(space::SM)
        .gap(space::XS)
        .radius(6.0)
        .items_center()
        .hover_fill(t.surface_subtle)
        .hover_motion(MOTION, MOTION)
        .role("menuitem")
        .label(label)
        .child(icon.el(t.text, 16.0))
        .child(text(label).nowrap().font(t.ui(14.0, 400.0)).color(t.text))
}

fn surfaces_section(t: &Theme) -> El {
    let sheet_body = col()
        .gap(space::MD)
        .child(
            text("Nothing is uploaded. Cleanup runs on this machine.")
                .wrap()
                .font(t.ui(14.0, 400.0))
                .color(t.text_muted),
        )
        .child(
            row()
                .gap(space::SM)
                .child(button_secondary(t, "Cancel", Some(Icon::Close), false))
                .child(button_primary(t, "Apply cleanup", Some(Icon::Check), false)),
        );

    let sheet = sheet(t, "Cleanup", 360.0, sheet_body, true);

    let right = col()
        .gap(space::LG)
        .child(specimen(
            t,
            "Toast · bottom-left, 6 s",
            toast(t, "Cleanup applied", Some("Undo")),
        ))
        .child(specimen(
            t,
            "Tooltip · 500 ms delay",
            tooltip(t, "Export audio", Some("Ctrl E")),
        ))
        .child(specimen(
            t,
            "Popover",
            popover(
                t,
                col()
                    .gap(2.0)
                    .child(menu_row(t, Icon::File, "Rename"))
                    .child(menu_row(t, Icon::Plus, "Duplicate"))
                    .child(menu_row(t, Icon::Export, "Export…")),
            )
            .w(240.0),
        ));

    section(
        t,
        "Surfaces",
        row()
            .items_start()
            .gap(space::XL)
            .child(specimen(t, "Sheet · 16 radius, ambient shadow", sheet))
            .child(right),
    )
}

fn chrome_section(t: &Theme, dark: bool) -> El {
    let static_toggle = segmented::<State>(
        t,
        &["Light", "Dark"],
        if dark { 1 } else { 0 },
        "Theme",
        false,
        |_, _| {},
    );
    let bar = title_bar::<State>(t, false, static_toggle, false);

    section(
        t,
        "Chrome",
        col()
            .gap(space::MD)
            .child(
                text("The live window chrome is the band at the top: drag it, double-click to maximize, and use the caption buttons.")
                    .wrap()
                    .font(t.ui(14.0, 400.0))
                    .color(t.text_muted),
            )
            .child(
                col()
                    .w_full()
                    .radius(8.0)
                    .border(1.0, t.hairline)
                    .clip_rounded(8.0)
                    .child(bar),
            ),
    )
}

/// One scrollable gallery page.
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = s.dark.unwrap_or(cx.system_dark());
    let t = Theme::of(dark);

    let theme_toggle = segmented::<State>(
        &t,
        &["Light", "Dark"],
        if dark { 1 } else { 0 },
        "Theme",
        false,
        |s, i| s.dark = Some(i == 1),
    );
    let bar = title_bar::<State>(&t, cx.is_maximized(), theme_toggle, true);

    let page = col()
        .w_full()
        .padding(space::XL)
        .gap(space::SECTION)
        .child(buttons_section(&t))
        .child(icons_section(&t))
        .child(inputs_section(&t, s))
        .child(controls_section(&t, s))
        .child(surfaces_section(&t))
        .child(chrome_section(&t, dark));

    let content = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(page);

    let mut root = col()
        .w_full()
        .h_full()
        .fill(t.canvas)
        .child(bar)
        .child(content);

    if s.toast_until > 0.0 {
        root = root.child(
            el().pin(Some(space::XL), None, None, Some(space::XL))
                .child(toast(&t, s.toast_message, Some("Undo")))
                .on_press(|s: &mut State| s.toast_until = 0.0),
        );
    }
    root
}

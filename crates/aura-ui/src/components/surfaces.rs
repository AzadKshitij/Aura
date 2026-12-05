//! Surfaces: sheets, toasts, tooltips and popovers.

use rune::{El, Shadow, col, el, row, text};

use crate::components::buttons::button_icon;
use crate::icons::{Glyph, icon};
use crate::theme::{MOTION, Theme, radius, space};

fn ambient(t: &Theme) -> Shadow {
    Shadow {
        y: 12.0,
        blur: 32.0,
        color: t.shadow,
        ..Shadow::default()
    }
}

/// A surface panel with a headline and an optional close control.
pub fn sheet(t: &Theme, title: &str, width: f32, content: El, show_close: bool) -> El {
    let mut header = row()
        .items_center()
        .gap(space::SM)
        .child(text(title).nowrap().font(t.ui(22.0, 600.0)).color(t.text))
        .child(el().grow(1.0));
    if show_close {
        header = header.child(button_icon(t, Glyph::Close, "Close", None, false));
    }
    col()
        .w(width)
        .padding(space::LG)
        .gap(space::MD)
        .radius(radius::LG)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .box_shadow(ambient(t))
        .role("dialog")
        .label(title)
        .child(header)
        .child(content)
}

/// An ink surface with paper text and one action, shown bottom-left for six seconds.
pub fn toast(t: &Theme, message: &str, action: Option<&str>) -> El {
    let mut body = row()
        .padding(space::SM + 4.0)
        .gap(space::MD)
        .radius(radius::MD)
        .items_center()
        .fill(t.text)
        .role("status")
        .label(match action {
            Some(action) => format!("{message}. {action}"),
            None => message.to_owned(),
        })
        .child(
            text(message)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.canvas),
        );
    if let Some(action) = action {
        body = body.child(
            text(action)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.signal),
        );
    }
    body
}

/// A toast whose action is a real button (GLB-02). The message is inert text; only the action
/// takes focus and runs `on_action`, so clicking near the notice never performs the action.
pub fn toast_action<S: 'static>(
    t: &Theme,
    message: &str,
    action: &str,
    glyph: Glyph,
    shortcut: Option<&str>,
    on_action: impl Fn(&mut S) + 'static,
) -> El {
    let mut button = row()
        .h(24.0)
        .px(space::SM)
        .gap(space::XS)
        .center()
        .radius(radius::SM)
        .role("button")
        .label(action)
        .help(action)
        .child(icon(glyph, t.signal))
        .child(
            text(action)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.signal),
        )
        .focusable(true)
        .focus_ring(2.0, 2.0, t.canvas)
        .hover_fill(t.canvas.alpha(0.10))
        .press_fill(t.canvas.alpha(0.18))
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION)
        .on_press(move |s: &mut S| on_action(s));
    if let Some(shortcut) = shortcut {
        button = button.help_keys([shortcut]);
    }

    row()
        .padding(space::SM + 4.0)
        .gap(space::MD)
        .radius(radius::MD)
        .items_center()
        .fill(t.text)
        .role("status")
        .label(format!("{message}. {action}"))
        .child(
            text(message)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.canvas),
        )
        .child(button)
}

/// The tooltip pill: 12 pt paper text on ink, with an optional mono shortcut at the right.
///
/// Attach `.help(..)` (and `.help_keys(..)`) to the trigger; Rune opens it after its hover delay.
/// This function draws the surface the gallery shows.
pub fn tooltip(t: &Theme, label: &str, shortcut: Option<&str>) -> El {
    let mut body = row()
        .h(28.0)
        .px(space::SM)
        .gap(space::SM + 4.0)
        .radius(radius::SM)
        .items_center()
        .fill(t.text)
        .role("tooltip")
        .label(label)
        .child(text(label).nowrap().font(t.ui(12.0, 500.0)).color(t.canvas));
    if let Some(shortcut) = shortcut {
        body = body.child(
            text(shortcut)
                .nowrap()
                .font(t.mono(12.0, 500.0))
                .color(t.canvas.alpha(0.65)),
        );
    }
    body
}

/// A small floating surface anchored to its trigger, with the sheet's ambient shadow.
pub fn popover(t: &Theme, content: El) -> El {
    col()
        .padding(space::SM)
        .gap(space::SM)
        .radius(radius::MD)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .box_shadow(ambient(t))
        .role("dialog")
        .label("Popover")
        .child(content)
}

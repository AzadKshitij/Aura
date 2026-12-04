//! Buttons: primary, secondary, icon and icon-with-label.

use rune::{El, el, row, text};

use crate::theme::{MOTION, Theme, radius, space};

fn interact(e: El, t: &Theme, disabled: bool) -> El {
    if disabled {
        e.disabled(true).focusable(false).opacity(0.4)
    } else {
        e.focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
    }
}

/// The one vermilion action on a screen: 40 pt tall, ink label, `signal` fill.
pub fn button_primary(t: &Theme, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(40.0)
        .px(space::MD)
        .radius(radius::MD)
        .center()
        .fill(t.signal)
        .role("button")
        .label(label)
        .child(
            text(label)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.on_signal),
        );
    if !disabled {
        body = body.hover_fill(t.signal_hover).press_fill(t.signal_hover);
    }
    interact(body, t, disabled)
}

/// A quiet surface action: surface fill, 1 px hairline, ink label.
pub fn button_secondary(t: &Theme, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(40.0)
        .px(space::MD)
        .radius(radius::MD)
        .center()
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(label)
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

/// A 28 × 28 icon control with its own tooltip and accessible label.
pub fn button_icon(
    t: &Theme,
    glyph: &str,
    label: &str,
    shortcut: Option<&str>,
    disabled: bool,
) -> El {
    let mut body = el()
        .size(28.0, 28.0)
        .radius(radius::SM)
        .center()
        .fill(t.surface.alpha(0.0))
        .border(1.0, t.hairline)
        .role("button")
        .label(label)
        .help(label)
        .child(text(glyph).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    if let Some(shortcut) = shortcut {
        body = body.help_keys([shortcut]);
    }
    interact(body, t, disabled)
}

/// A secondary button with a 16 pt leading glyph.
pub fn button_with_icon(t: &Theme, glyph: &str, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(40.0)
        .pl(space::SM + 4.0)
        .pr(space::MD)
        .gap(space::SM)
        .radius(radius::MD)
        .center_y()
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(label)
        .child(text(glyph).nowrap().font(t.ui(16.0, 500.0)).color(t.text))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

//! Buttons: primary, secondary, icon, toolbar secondary and menu rows.

use rune::{El, Tx, el, row, text};

use crate::icons::{Glyph, icon};
use crate::theme::{MOTION, Theme, radius, space};

/// A 16 pt icon beside 14 pt text sits optically centred when it rises by this much: the cap
/// height's centre is half a point above the line box's centre at 14/20.
const CAP_ALIGN: f32 = -0.5;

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

/// A leading 16 pt icon centred on the label's cap height.
fn leading(t: &Theme, glyph: Glyph) -> El {
    icon(glyph, t.text).offset(0.0, CAP_ALIGN)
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

/// The toolbar's primary action: [`button_primary`]'s fill and label at the bar's 32 pt control
/// height and 6 pt radius, so it lines up with the secondary verbs beside it.
pub fn button_primary_toolbar(t: &Theme, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(32.0)
        .px(space::MD)
        .radius(radius::SM)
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

/// A quiet inline action: a label only, no fill or hairline, muted until hovered. For controls
/// that sit inside another bordered row, such as the export destination's `Change…`.
pub fn button_quiet(t: &Theme, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(28.0)
        .px(space::SM)
        .radius(radius::SM)
        .center()
        .fill(t.clear())
        .role("button")
        .label(label)
        .child(
            text(label)
                .nowrap()
                .font(t.ui(14.0, 500.0))
                .color(t.text_muted),
        );
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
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
    glyph: Glyph,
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
        .child(icon(glyph, t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    if let Some(shortcut) = shortcut {
        body = body.help_keys([shortcut]);
    }
    interact(body, t, disabled)
}

/// A secondary button with a 16 pt leading glyph and a 14 pt label.
pub fn button_with_icon(t: &Theme, glyph: Glyph, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(40.0)
        .pl(space::SM + 4.0)
        .pr(space::MD)
        .gap(space::SM)
        .center_y()
        .radius(radius::MD)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(label)
        .child(leading(t, glyph))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

/// The 44 pt toolbar's compact secondary action: 32 pt tall, surface, hairline, icon and label.
pub fn button_toolbar(t: &Theme, glyph: Glyph, label: &str, disabled: bool) -> El {
    let mut body = row()
        .h(32.0)
        .pl(space::SM + 2.0)
        .pr(space::SM + 4.0)
        .gap(space::SM - 1.0)
        .center_y()
        .radius(radius::SM)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(label)
        .child(leading(t, glyph))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

/// [`button_toolbar`] without its label, for a narrow window: a 32 pt square with the glyph
/// centred. The label stays as the accessible name and the tooltip, so nothing is lost.
pub fn button_toolbar_icon(t: &Theme, glyph: Glyph, label: &str, disabled: bool) -> El {
    let mut body = row()
        .size(32.0, 32.0)
        .radius(radius::SM)
        .center()
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(label)
        .help(label)
        .child(icon(glyph, t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

/// One 32 pt menu row with a 16 pt leading icon. Disabled rows dim icon and label together.
pub fn menu_row<S: 'static>(
    t: &Theme,
    glyph: Glyph,
    label: &str,
    key: &str,
    enabled: bool,
    action: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mut body = row()
        .key(key)
        .h(32.0)
        .w_full()
        .px(space::SM)
        .gap(space::SM)
        .center_y()
        .radius(radius::SM)
        .fill(t.surface.alpha(0.0))
        .role("button")
        .label(label)
        .child(leading(t, glyph))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if enabled {
        body = body
            .hover_fill(t.surface_subtle)
            .press_fill(t.neutral_90)
            .hover_motion(MOTION, MOTION)
            .press_motion(MOTION, MOTION)
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .on_press_tx(action);
    } else {
        body = body.disabled(true).opacity(0.4);
    }
    body
}

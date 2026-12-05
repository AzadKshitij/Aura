//! Buttons: primary, secondary, icon, compact toolbar action and icon-with-label.

use rune::color::Color;
use rune::{El, el, row, text};

use crate::icons::Icon;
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

/// The frame a 40 pt action button uses, with or without a leading icon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonFrame {
    pub height: f32,
    pub pad_x: f32,
    pub gap: f32,
}

/// Both variants build from this one frame, so an icon can never change a button's height or
/// padding. The unit test pins it.
pub fn action_frame(_icon: Option<Icon>) -> ButtonFrame {
    ButtonFrame {
        height: 40.0,
        pad_x: space::MD,
        gap: space::SM,
    }
}

/// The decorative leading icon; the label is what a screen reader reads.
fn with_icon(body: El, icon: Option<Icon>, color: Color) -> El {
    match icon {
        Some(icon) => body.child(icon.el(color, 16.0)),
        None => body,
    }
}

/// The one vermilion action on a screen: 40 pt tall, ink label, `signal` fill. The icon follows
/// the label colour (`on_signal`) and dims with the button when disabled.
pub fn button_primary(t: &Theme, label: &str, icon: Option<Icon>, disabled: bool) -> El {
    let frame = action_frame(icon);
    let mut body = row()
        .h(frame.height)
        .px(frame.pad_x)
        .gap(frame.gap)
        .radius(radius::MD)
        .center()
        .fill(t.signal)
        .role("button")
        .label(label);
    body = with_icon(body, icon, t.on_signal).child(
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

/// A quiet surface action: surface fill, 1 px hairline, ink label. The icon follows the label
/// (`text`).
pub fn button_secondary(t: &Theme, label: &str, icon: Option<Icon>, disabled: bool) -> El {
    let frame = action_frame(icon);
    let mut body = row()
        .h(frame.height)
        .px(frame.pad_x)
        .gap(frame.gap)
        .radius(radius::MD)
        .center()
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(label);
    body = with_icon(body, icon, t.text)
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

/// A 28 × 28 icon control with its own tooltip and accessible label.
pub fn button_icon(
    t: &Theme,
    icon: Icon,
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
        .child(icon.el(t.text, 16.0));
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    if let Some(shortcut) = shortcut {
        body = body.help_keys([shortcut]);
    }
    interact(body, t, disabled)
}

/// A secondary button with a real 16 pt leading icon in place of a glyph string.
pub fn button_with_icon(t: &Theme, icon: Icon, label: &str, disabled: bool) -> El {
    button_secondary(t, label, Some(icon), disabled)
}

/// A 28 pt toolbar action: a real icon plus the full word while the toolbar has room. Without a
/// label it is the 28 × 28 icon button, tooltip and all. Both variants are 28 pt tall, so the
/// row stays inside the 44 pt toolbar.
pub fn button_compact(
    t: &Theme,
    icon: Icon,
    label: Option<&str>,
    accessible: &str,
    shortcut: Option<&str>,
    disabled: bool,
) -> El {
    let Some(label) = label else {
        return button_icon(t, icon, accessible, shortcut, disabled);
    };
    let mut body = row()
        .h(28.0)
        .px(space::SM)
        .gap(space::XS)
        .radius(radius::SM)
        .center_y()
        .fill(t.surface)
        .border(1.0, t.hairline)
        .role("button")
        .label(accessible)
        .help(accessible)
        .child(icon.el(t.text, 16.0))
        .child(text(label).nowrap().font(t.ui(14.0, 500.0)).color(t.text));
    if let Some(shortcut) = shortcut {
        body = body.help_keys([shortcut]);
    }
    if !disabled {
        body = body.hover_fill(t.surface_subtle).press_fill(t.neutral_90);
    }
    interact(body, t, disabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_icon_never_changes_an_action_buttons_frame() {
        let plain = action_frame(None);
        let with = action_frame(Some(Icon::Check));
        assert_eq!(plain, with, "height, padding and gap are shared");
        assert_eq!(plain.height, 40.0);
        assert_eq!(plain.pad_x, space::MD);
        assert_eq!(plain.gap, space::SM);
    }
}

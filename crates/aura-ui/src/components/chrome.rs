//! The app-drawn window chrome: wordmark, drag band and Windows caption buttons.

use rune::{El, Tx, el, row, text};

use crate::icons::{Glyph, icon_at};
use crate::theme::{MOTION, Theme, radius, space};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caption {
    Minimize,
    Maximize,
    Close,
}

/// The two overlapping squares Windows draws for restore.
fn restore_glyph(t: &Theme) -> El {
    el().size(10.0, 10.0)
        .child(el().size(8.0, 8.0).absolute(2.0, 0.0).border(1.0, t.text))
        .child(
            el().size(8.0, 8.0)
                .absolute(0.0, 2.0)
                .fill(t.canvas)
                .border(1.0, t.text),
        )
}

fn caption<S: 'static>(t: &Theme, kind: Caption, maximized: bool, interactive: bool) -> El {
    let label = match kind {
        Caption::Minimize => "Minimize",
        Caption::Maximize if maximized => "Restore",
        Caption::Maximize => "Maximize",
        Caption::Close => "Close",
    };
    let mut button = el()
        .w(46.0)
        .h(56.0)
        .center()
        .role("button")
        .label(label)
        .hover_fill(t.surface_subtle)
        .press_fill(t.neutral_90)
        .hover_motion(MOTION, MOTION)
        .press_motion(MOTION, MOTION);

    match kind {
        Caption::Minimize => {
            button = button.child(el().size(10.0, 1.0).fill(t.text));
        }
        Caption::Maximize => {
            button = if maximized {
                button.child(restore_glyph(t))
            } else {
                button.child(el().size(10.0, 10.0).border(1.0, t.text))
            };
        }
        Caption::Close => {
            // Our own X, ink at rest and the system white once the red hover is under it. The two
            // copies swap with group opacity so the glyph keeps the caption's system colour
            // without a text "✕".
            let cross = el()
                .size(10.0, 10.0)
                .child(icon_at(Glyph::Close, t.text, 0.625).group_opacity(1.0, 0.0))
                .child(
                    icon_at(Glyph::Close, t.on_caption_close, 0.625)
                        .absolute(0.0, 0.0)
                        .group_opacity(0.0, 1.0),
                );
            button = button
                .hover_fill(t.caption_close)
                .press_fill(t.caption_close)
                .hover_group()
                .child(cross);
        }
    }

    if interactive {
        button = button.on_press_tx(move |_: &mut S, tx: &mut Tx| match kind {
            Caption::Minimize => tx.minimize(),
            Caption::Maximize => tx.toggle_maximized(),
            Caption::Close => tx.close_window(),
        });
    }
    button
}

/// The 56 pt band the app draws itself. It is the window drag region; the caption buttons keep
/// their presses. `trailing` is placed before the caption group (the gallery's theme switch).
pub fn title_bar<S: 'static>(t: &Theme, maximized: bool, trailing: El, interactive: bool) -> El {
    title_bar_with::<S>(t, maximized, Vec::new(), vec![trailing], interactive)
}

/// The title bar with content in both clusters: `leading` follows the wordmark, `trailing` sits
/// before the caption buttons. Edit uses it for the take title, format chips and overflow control.
pub fn title_bar_with<S: 'static>(
    t: &Theme,
    maximized: bool,
    leading: Vec<El>,
    trailing: Vec<El>,
    interactive: bool,
) -> El {
    let captions = row()
        .h(56.0)
        .child(caption::<S>(t, Caption::Minimize, maximized, interactive))
        .child(caption::<S>(t, Caption::Maximize, maximized, interactive))
        .child(caption::<S>(t, Caption::Close, maximized, interactive));

    let mut left = row()
        .items_center()
        .gap(space::SM)
        .child(el().size(8.0, 8.0).radius(radius::FULL).fill(t.signal))
        .child(text("Aura").nowrap().font(t.ui(16.0, 600.0)).color(t.text));
    for item in leading {
        left = left.child(item);
    }

    let mut right = row().h(56.0).items_center().gap(space::XS);
    for item in trailing {
        right = right.child(item);
    }
    right = right.child(captions);

    row()
        .w_full()
        .h(56.0)
        .items_center()
        .gap(space::SM)
        .pl(space::MD)
        .fill(t.canvas)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.hairline)
        .window_drag()
        .child(left)
        .child(el().grow(1.0))
        .child(right)
}

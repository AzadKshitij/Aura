//! Text input field.

use rune::{Align, El, TextEdit, row, text, text_input};

use crate::theme::{Theme, radius, space};

/// A 40 pt single-line field. The leading glyph is optional; the field itself keeps the edit
/// binding, so it stays a working input in either layout.
pub fn input_field<S: 'static>(
    t: &Theme,
    edit: &TextEdit,
    label: &str,
    placeholder: &str,
    leading: Option<&str>,
    disabled: bool,
    access: impl for<'a> Fn(&'a mut S) -> &'a mut TextEdit + 'static,
) -> El {
    let opacity = if disabled { 0.4 } else { 1.0 };
    let field = text_input(edit, t.ui(14.0, 400.0))
        .single_line()
        .h(40.0)
        .px(space::SM + 4.0)
        .radius(radius::MD)
        .fill(t.surface)
        .border(1.0, t.hairline)
        .color(t.text)
        .caret(t.text, t.selection_tint)
        .placeholder(placeholder, t.text_muted)
        .align_y(Align::Center)
        .role("textbox")
        .label(label)
        .disabled(disabled)
        .on_edit(access);

    match leading {
        None => field.opacity(opacity).focus_within_ring(2.0, 2.0, t.text),
        Some(glyph) => {
            let inner = field
                .h_full()
                .grow(1.0)
                .px(0.0)
                .fill(t.surface.alpha(0.0))
                .border(0.0, t.hairline)
                .no_focus_ring();
            row()
                .h(40.0)
                .w_full()
                .items_center()
                .gap(space::SM)
                .pl(space::SM + 4.0)
                .pr(space::SM + 4.0)
                .radius(radius::MD)
                .fill(t.surface)
                .border(1.0, t.hairline)
                .opacity(opacity)
                .disabled(disabled)
                .child(
                    text(glyph)
                        .nowrap()
                        .font(t.ui(14.0, 400.0))
                        .color(t.text_muted),
                )
                .child(inner)
                .focus_within_ring(2.0, 2.0, t.text)
        }
    }
}

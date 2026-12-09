//! Toggle, segmented control, slider and chip.

use std::rc::Rc;

use rune::{Align, El, col, el, row, text};

use crate::theme::{MOTION, Theme, radius, space};

type PickFn<S> = Rc<dyn Fn(&mut S, usize)>;
type ChangeFn<S> = Rc<dyn Fn(&mut S, f32)>;

/// The range and copy of a slider.
pub struct SliderSpec<'a> {
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub display: &'a str,
    pub label: &'a str,
    pub disabled: bool,
}

/// The 32 × 18 switch drawing alone: no role, no focus. [`toggle`] wraps it; a list row that is
/// itself the control (the Cleanup dock's Found rows) draws it as the row's state mark.
pub fn toggle_track(t: &Theme, on: bool) -> El {
    let (track_fill, track_border) = if on {
        (t.text, 0.0)
    } else {
        (t.surface_subtle, 1.0)
    };
    let knob_x = if on { 32.0 - 2.0 - 14.0 } else { 2.0 };
    el().size(32.0, 18.0)
        .radius(radius::FULL)
        .fill(track_fill)
        .border(track_border, t.hairline)
        .motion(MOTION)
        .child(
            el().size(14.0, 14.0)
                .absolute(knob_x, 2.0)
                .radius(radius::FULL)
                .fill(t.surface)
                .motion(MOTION),
        )
}

/// A 32 × 18 track with a 14 pt knob, optionally labelled to the right.
pub fn toggle(
    t: &Theme,
    on: bool,
    label: Option<&str>,
    description: Option<&str>,
    disabled: bool,
) -> El {
    let track = toggle_track(t, on);

    let accessibility_label = label.unwrap_or("Toggle");
    let mut root = row()
        .items_center()
        .gap(space::SM + 4.0)
        .role("switch")
        .label(accessibility_label)
        .checked(on);
    if disabled {
        root = root.opacity(0.4).disabled(true);
    } else {
        root = root.focusable(true);
    }

    let mut track = track;
    if !disabled {
        track = track.focus_ring(2.0, 2.0, t.text);
    }
    root = root.child(track);

    if label.is_some() || description.is_some() {
        let mut copy = col().gap(2.0);
        if let Some(label) = label {
            copy = copy.child(
                text(label)
                    .nowrap()
                    .font(t.ui(14.0, 500.0))
                    .color(t.text)
                    .a11y_hidden(),
            );
        }
        if let Some(description) = description {
            copy = copy.child(
                text(description)
                    .nowrap()
                    .font(t.ui(12.0, 500.0))
                    .color(t.text_muted)
                    .a11y_hidden(),
            );
        }
        root = root.child(copy);
    }
    root
}

/// An equal-segment switch over a `surface_subtle` track.
pub fn segmented<S: 'static>(
    t: &Theme,
    options: &[&str],
    selected: usize,
    label: &str,
    disabled: bool,
    on_pick: impl Fn(&mut S, usize) + 'static,
) -> El {
    segmented_with_disabled(t, options, &[], selected, label, disabled, on_pick)
}

/// A segmented switch where individual options can be unavailable. A per-option disabled
/// segment stays visible but dims to 40% and takes no press, which is how Export shows MP3
/// before its encoder exists (EXP-04). `options_disabled[i]` is ignored past the last option.
pub fn segmented_with_disabled<S: 'static>(
    t: &Theme,
    options: &[&str],
    options_disabled: &[bool],
    selected: usize,
    label: &str,
    disabled: bool,
    on_pick: impl Fn(&mut S, usize) + 'static,
) -> El {
    segmented_impl(
        t,
        options,
        options_disabled,
        selected,
        label,
        disabled,
        false,
        on_pick,
    )
}

/// A compact segmented switch for the Cleanup dock's Start from row: a 36 pt track, 2 pt
/// inset, 32 pt segments (the minimum hit height, 4.5 rule 2) with 8 pt side padding and a
/// 12 pt label.
pub fn segmented_compact<S: 'static>(
    t: &Theme,
    options: &[&str],
    selected: usize,
    label: &str,
    disabled: bool,
    on_pick: impl Fn(&mut S, usize) + 'static,
) -> El {
    segmented_impl(t, options, &[], selected, label, disabled, true, on_pick)
}

/// The shared body of every segmented switch. `compact` swaps the default 40 pt track
/// for the 36 pt dock metrics.
#[allow(clippy::too_many_arguments)]
fn segmented_impl<S: 'static>(
    t: &Theme,
    options: &[&str],
    options_disabled: &[bool],
    selected: usize,
    label: &str,
    disabled: bool,
    compact: bool,
    on_pick: impl Fn(&mut S, usize) + 'static,
) -> El {
    let (track_h, track_pad, segment_h, segment_px, label_size) = if compact {
        (36.0, 2.0, 32.0, 8.0, 12.0)
    } else {
        (40.0, 3.0, 34.0, space::SM + 4.0, 14.0)
    };
    let pick: PickFn<S> = Rc::new(on_pick);
    let mut track = row()
        .h(track_h)
        .padding(track_pad)
        .radius(radius::MD)
        .fill(t.surface_subtle)
        .role("radiogroup")
        .label(label);

    for (i, option) in options.iter().enumerate() {
        let active = i == selected;
        let option_off = options_disabled.get(i).copied().unwrap_or(false);
        let mut segment = row()
            .h(segment_h)
            .grow(1.0)
            .px(segment_px)
            .radius(radius::SM)
            .center()
            .role("radio")
            .label(*option)
            .checked(active)
            .child(
                text(*option)
                    .nowrap()
                    .font(t.ui(label_size, 500.0))
                    .color(if active { t.canvas } else { t.text }),
            );
        if active {
            segment = segment.fill(t.text);
        } else {
            segment = segment.fill(t.surface.alpha(0.0));
            if !disabled && !option_off {
                segment = segment.hover_fill(t.neutral_90);
            }
        }
        if disabled || option_off {
            segment = segment.disabled(true);
            // The whole track dims below; a single unavailable option dims on its own.
            if !disabled {
                segment = segment.opacity(0.4);
            }
        } else {
            let pick = Rc::clone(&pick);
            segment = segment
                .focusable(true)
                .focus_ring(2.0, 2.0, t.text)
                .hover_motion(MOTION, MOTION)
                .on_press(move |s: &mut S| pick(s, i));
        }
        track = track.child(segment);
    }

    if disabled {
        track.opacity(0.4).disabled(true)
    } else {
        track
    }
}

const SLIDER_WIDTH: f32 = 180.0;
/// The track is 32 pt tall so the whole row is a hit target; the rail and knob stay centred.
const SLIDER_HEIGHT: f32 = 32.0;
const KNOB: f32 = 14.0;

/// A 4 pt rail with an ink fill, a 14 pt knob and a mono value to the right. Dragging, arrow
/// keys, Home/End and assistive `SetValue` all route through `on_change`.
pub fn slider<S: 'static>(
    t: &Theme,
    value: f32,
    range: SliderSpec<'_>,
    on_change: impl Fn(&mut S, f32) + 'static,
) -> El {
    let display = range.display;
    let track = slider_track(t, value, range, SLIDER_WIDTH, on_change);
    row().gap(space::MD).items_center().child(track).child(
        text(display)
            .nowrap()
            .w(56.0)
            .align(Align::End)
            .font(t.mono(14.0, 500.0))
            .color(t.text),
    )
}

/// The slider's track and knob alone, `width` points wide, for a layout that sizes it to the
/// room it has and draws the value itself.
pub fn slider_track<S: 'static>(
    t: &Theme,
    value: f32,
    range: SliderSpec<'_>,
    width: f32,
    on_change: impl Fn(&mut S, f32) + 'static,
) -> El {
    let slider_width = width.max(KNOB * 2.0);
    let SliderSpec {
        min,
        max,
        step,
        display: _,
        label,
        disabled,
    } = range;
    let span = (max - min).max(f32::EPSILON);
    let frac = ((value - min) / span).clamp(0.0, 1.0);
    let knob_x = frac * (slider_width - KNOB);

    let mut track = el()
        .size(slider_width, SLIDER_HEIGHT)
        .fill(t.surface.alpha(0.0))
        .role("slider")
        .label(label)
        .range_value(value as f64, min as f64, max as f64)
        .range_step(step as f64)
        .child(
            el().size(slider_width, 4.0)
                .absolute(0.0, (SLIDER_HEIGHT - 4.0) * 0.5)
                .radius(radius::FULL)
                .fill(t.surface_subtle),
        )
        .child(
            el().size((frac * slider_width).max(0.0), 4.0)
                .absolute(0.0, (SLIDER_HEIGHT - 4.0) * 0.5)
                .radius(radius::FULL)
                .fill(t.text)
                .motion(MOTION),
        )
        .child(
            el().size(KNOB, KNOB)
                .absolute(knob_x, (SLIDER_HEIGHT - KNOB) * 0.5)
                .radius(radius::FULL)
                .fill(t.surface)
                .border(1.0, t.text)
                .motion(MOTION),
        );

    if disabled {
        track = track.disabled(true).opacity(0.4);
    } else {
        let change: ChangeFn<S> = Rc::new(on_change);
        let drag = Rc::clone(&change);
        let keys = Rc::clone(&change);
        let limits = Rc::clone(&change);
        let set = Rc::clone(&change);
        track = track
            .focusable(true)
            .focus_ring(2.0, 2.0, t.text)
            .on_drag(move |s: &mut S, d, _tx| {
                let f = ((d.x - KNOB * 0.5) / (slider_width - KNOB)).clamp(0.0, 1.0);
                drag(s, min + f * span);
            })
            .on_step(move |s: &mut S, delta, _tx| {
                keys(s, (value + delta as f32 * step).clamp(min, max));
            })
            .on_step_limit(move |s: &mut S, end, _tx| {
                limits(s, if end { max } else { min });
            })
            .on_set_value(move |s: &mut S, v, _tx| {
                set(s, (v as f32).clamp(min, max));
            });
    }

    track
}

/// Chip tone: moss for on-device readiness, neutral for everything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipTone {
    Ready,
    Neutral,
}

pub fn chip(t: &Theme, tone: ChipTone, label: &str, dot: bool) -> El {
    let (fill, dot_color) = match tone {
        ChipTone::Ready => (t.ready_tint, t.ready),
        ChipTone::Neutral => (t.surface_subtle, t.text_muted),
    };
    let mut body = row()
        .h(24.0)
        .px(space::SM + 2.0)
        .gap(space::SM - 2.0)
        .radius(radius::FULL)
        .center_y()
        .fill(fill)
        .role("status")
        .label(label);
    if dot {
        body = body.child(el().size(6.0, 6.0).radius(radius::FULL).fill(dot_color));
    }
    body.child(text(label).nowrap().font(t.ui(12.0, 500.0)).color(t.text))
}
